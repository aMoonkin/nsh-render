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
//! [`Message::Tick`] out to every visible worker. A worker blocks on its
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
//! worker notices a lost or replaced device through [`Message::Wake`], which
//! the domain's device-lost callback and every new generation send.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nsh_render::{
    PhysicalSize, PresentMode, ReadbackRequest, ReadbackResult, RenderError, RenderFrame,
    RenderStats, SceneUpdate, UpdateQueue,
};
use serde_json::{Value as JsonValue, json};

mod domain;
mod readback;
mod shared;
#[cfg(target_vendor = "apple")]
mod surface;
mod target;

pub use domain::{AdapterLuid, RecoveryOptions, WgpuContext, WgpuDeviceDomain, WgpuOptions};
#[cfg(target_vendor = "apple")]
pub use objc2_io_surface::IOSurfaceRef;
use readback::ReadbackService;
#[cfg(target_os = "windows")]
pub use shared::{SharedHandles, SharedTexturePool};
pub use target::{AlphaMode, ColorSpace, TargetCapabilities, TargetPreference};
pub use wgpu;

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
    readback: &'a mut ReadbackService,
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

/// A running scene. Methods are cheap, non-blocking channel operations.
#[derive(Clone)]
pub struct WgpuHandle {
    tx: Sender<Message>,
    event_sink: EventSink,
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
        self.send(Message::Update(update));
    }

    /// Changes the physical target size.
    pub fn resize(&self, size: PhysicalSize) {
        self.send(Message::Resize(size));
    }

    /// Enables or disables continuous rendering.
    pub fn set_continuous(&self, continuous: bool) {
        self.send(Message::Continuous(continuous));
    }

    /// Reports whether the viewport is visible. While it is not, the
    /// domain sends the worker no ticks: a hidden, minimized, occluded,
    /// off-screen or zero-sized viewport does not tick, render or wake.
    /// When it shows again the worker is marked dirty, so the first tick
    /// after that renders.
    pub fn set_visible(&self, visible: bool) {
        // Gate the clock first: the worker stops receiving ticks at once,
        // and the `Visible` message (ordered before later ticks through the
        // same channel) marks it dirty when it shows again.
        self.clock.0.clock_set_visible(self.clock.1, visible);
        self.send(Message::Visible(visible));
    }

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the domain-level `WgpuOptions::frame_rate` fallback). The domain
    /// asks the platform's clock for the highest rate among its visible
    /// viewports, and the worker skips a tick that arrives sooner than its
    /// own cap.
    pub fn set_frame_rate(&self, frame_rate: Option<u32>) {
        self.clock.0.clock_set_frame_rate(
            self.clock.1,
            frame_rate.or(self.clock.0.options().frame_rate),
        );
        self.send(Message::FrameRate(frame_rate));
    }

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical input point covers. The scene reads it as
    /// [`WgpuContext::scale_factor`] when it converts logical pointer
    /// positions to physical texel coordinates.
    pub fn set_scale_factor(&self, scale_factor: f32) {
        self.send(Message::ScaleFactor(scale_factor));
    }

    /// Requests worker shutdown without joining it on the caller's thread.
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Message::Shutdown);
    }

    /// Resets the scene's CPU-side state: pending updates are dropped, any
    /// overload episode is forgotten and the scene's [`WgpuScene::reset`]
    /// runs so it can forget derived state — the application resends its
    /// props next. GPU resources are not rebuilt (rebuilding them is
    /// `teardown`/`setup`'s job, on device recovery); rendering continues.
    pub fn reset(&self) {
        self.send(Message::Reset);
    }

    fn send(&self, message: Message) {
        match self.tx.try_send(message) {
            Ok(()) => {
                if let Some(dropped) = self.overload.note_delivery() {
                    emit_overload_recovered(&self.event_sink, dropped);
                }
            }
            Err(TrySendError::Full(_)) => {
                if self.overload.note_drop() == 1 {
                    (self.event_sink)(RenderEvent::Error(RenderError::new(
                        "ERR_NSH_QUOTA_EXCEEDED",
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
    (event_sink)(RenderEvent::Business {
        name: "overloadRecovered".into(),
        data: json!({ "dropped": dropped }),
    });
}

pub(crate) fn spawn<S: WgpuScene>(
    domain: WgpuDeviceDomain,
    scene: S,
    frame_sink: FrameSink,
    event_sink: EventSink,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(domain.options().update_capacity.max(1));
    let clock = (domain.clone(), domain.clock_subscribe(tx.clone()));
    let worker_events = event_sink.clone();
    let overload = Arc::new(OverloadLatch::default());
    let worker_overload = overload.clone();
    let progress = Arc::new(AtomicU64::new(0));
    let worker_progress = progress.clone();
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
                worker_overload,
            );
            worker.progress = worker_progress;
            worker.run()
        })
        .expect("create the wgpu render worker");
    WgpuHandle {
        tx,
        event_sink,
        clock,
        overload,
        progress,
    }
}

/// The next worker id: several workers share a domain, so the domain id
/// alone does not say which viewport a pacing line is from.
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(1);

/// What a worker's channel carries. `Tick`, `Visible` and `Wake` are the
/// clock's; the rest are the application's.
#[derive(Debug)]
pub(crate) enum Message {
    Update(SceneUpdate),
    Resize(PhysicalSize),
    Continuous(bool),
    /// One vsync of the domain's logical clock: the platform clock's
    /// timestamp and the vsync's period, both in seconds, and when the
    /// domain queued the tick (the pacing log's latency base).
    Tick {
        now: f64,
        interval: f64,
        queued_at: Instant,
    },
    /// The platform showed or hid the viewport.
    Visible(bool),
    /// The viewport's frame-rate cap changed (`None`: the domain fallback).
    FrameRate(Option<u32>),
    /// The viewport's logical-to-physical scale changed.
    ScaleFactor(f32),
    /// Wakes a blocked worker without a tick (a lost or replaced device).
    Wake,
    /// The application dropped its state or asked to start over: pending
    /// updates are stale by definition.
    Reset,
    Shutdown,
}

/// Forced-failure switches for recovery diagnostics, read once at spawn.
/// Both are off by default and exist to exercise recovery on demand:
///
/// - `NSH_RENDER_FORCE_DEVICE_LOST=<serial>` destroys the device right after
///   frame `serial` is submitted, driving the real device-loss path
///   (`wgpu::Device::destroy` → the domain's lost callback → a restart).
/// - `NSH_RENDER_FORCE_SETUP_FAILURE=<n>` fails the worker's n-th `setup`
///   call (1-based, counting recovery retries) with
///   `ERR_NSH_RENDER_FORCED_FAILURE` instead of running it.
struct Diagnostics {
    force_device_lost_at: Option<u64>,
    force_setup_failure_at: Option<u64>,
    forced_loss_fired: bool,
    setup_calls: u64,
}

impl Diagnostics {
    fn from_env() -> Self {
        Self {
            force_device_lost_at: env_serial("NSH_RENDER_FORCE_DEVICE_LOST"),
            force_setup_failure_at: env_serial("NSH_RENDER_FORCE_SETUP_FAILURE"),
            forced_loss_fired: false,
            setup_calls: 0,
        }
    }
}

fn env_serial(name: &str) -> Option<u64> {
    let value = std::env::var_os(name)?;
    match value.to_str().and_then(|value| value.parse::<u64>().ok()) {
        Some(serial) => Some(serial),
        None => {
            log::warn!("ignoring {name}={value:?}: expected a frame serial");
            None
        }
    }
}

/// One pacing phase's running average and worst case within a diagnostic
/// second.
#[derive(Default)]
struct Phase {
    count: u64,
    total: Duration,
    max: Duration,
}

impl Phase {
    fn record(&mut self, elapsed: Duration) {
        self.count += 1;
        self.total += elapsed;
        self.max = self.max.max(elapsed);
    }

    /// The average and the worst case, in milliseconds.
    fn read(&self) -> (f64, f64) {
        let average = if self.count == 0 {
            0.0
        } else {
            self.total.as_secs_f64() * 1000.0 / self.count as f64
        };
        (average, self.max.as_secs_f64() * 1000.0)
    }
}

/// The per-second diagnostic window behind the pacing log line: the frame
/// counters' deltas, what blocked the busy ticks, and where the time goes
/// from a tick being queued to its slot being reusable. Reset per line.
#[derive(Default)]
struct Pacing {
    started: Option<Instant>,
    ticks: u64,
    rendered: u64,
    displayed: u64,
    skipped_invisible: u64,
    skipped_capped: u64,
    skipped_busy: u64,
    /// Slot visits at busy ticks: still in flight.
    busy_in_flight: u64,
    /// Slot visits at busy ticks: excluded as the one on screen.
    busy_shown: u64,
    /// Slot visits at busy ticks: the display side reports it in use.
    busy_in_use: u64,
    /// Draining the update queue through `scene.update`.
    update: Phase,
    /// `scene.render` to `encoder.finish()` (the CPU encode).
    encode: Phase,
    /// Tick queued → its render started.
    tick_to_render: Phase,
    /// Submit → the GPU completion callback.
    submit_to_callback: Phase,
    /// Callback → the worker collecting it (the completion poll's quantum).
    callback_to_collect: Phase,
    /// Collect → presentation returned (the main-queue hop).
    collect_to_present: Phase,
    /// Submit → presentation returned: the whole presentation span,
    /// measured directly so its worst case is real, not a sum of the
    /// segments' averages.
    present: Phase,
    /// Present → the slot picked again for a new frame: the display-side
    /// retention (including the frame's tenure on screen) plus any idle
    /// time the pool did not wait on the slot. This is what throttles the
    /// pool when every slot is busy.
    present_to_free: Phase,
    /// Submit → the slot picked again (the whole slot cycle).
    cycle: Phase,
}

/// The last completed diagnostic second's phase timings as (average, max)
/// pairs in milliseconds. The per-frame stats carry this snapshot, so they
/// describe the same window the pacing log reports: a frame emitted
/// mid-window reports the previous full second, and a window without
/// renders reads as zero (as the measured rate decays to zero).
#[derive(Default, Clone, Copy)]
struct Timings {
    /// Draining the update queue through `scene.update`.
    update: (f64, f64),
    /// `scene.render` to `encoder.finish()`.
    encode: (f64, f64),
    /// Submit → the presenter returned.
    present: (f64, f64),
    /// Submit → the slot picked again (the whole slot cycle).
    cycle: (f64, f64),
}

enum TargetBacking {
    Readback {
        buffer: wgpu::Buffer,
        padded_bytes_per_row: u32,
    },
    #[cfg(target_vendor = "apple")]
    Surface {
        surface: objc2_core_foundation::CFRetained<IOSurfaceRef>,
    },
    #[cfg(target_os = "windows")]
    Shared {
        /// The pool this target belongs to.
        pool: Arc<SharedTexturePool>,
        /// The index of the target's texture in the pool.
        slot: usize,
        /// The shared texture a copy-mode frame is copied into; `None` when
        /// the frame renders into the shared texture directly.
        copy_target: Option<wgpu::Texture>,
    },
}

struct TargetSlot {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: PhysicalSize,
    in_flight: bool,
    backing: TargetBacking,
    /// When the occupying frame was submitted (the pacing log's base).
    submitted_at: Option<Instant>,
    /// When the occupying frame was handed to the presenter; read at the
    /// slot's next reuse for the retention phase timing.
    presented_at: Option<Instant>,
}

/// One frame completion of the current generation: slot index, frame serial,
/// when the completion callback fired, and the map/submission result.
type Completion = (usize, u64, Instant, Result<(), String>);

/// Everything derived from one device generation: the context, the target
/// pool, the presentation state and the completion channel. A restart drops
/// all of it; late completion callbacks of the old generation then fail to
/// send on their dropped channel, so no stale frame can be delivered.
struct Generation {
    cx: WgpuContext,
    slots: Vec<TargetSlot>,
    /// The byte count of one pooled target (width × height × the format's
    /// texel size), computed once when the pool is built, for the stats.
    target_bytes: u64,
    shown: Option<usize>,
    established: Instant,
    completed_tx: Sender<Completion>,
    completed: Receiver<Completion>,
}

impl Generation {
    /// The presenter and pool facts a stats snapshot reports: the
    /// machine-readable answer to how frames reach the screen right now.
    /// Three slots, so cheap enough to compute per emitted snapshot.
    fn facts(&self) -> GenerationFacts {
        let first = self.slots.first();
        GenerationFacts {
            generation: self.cx.generation,
            present_mode: first.map_or(PresentMode::default(), |slot| present_mode(&slot.backing)),
            target: first.map_or(PhysicalSize::default(), |slot| slot.size),
            target_bytes: self.target_bytes,
            pool_slots: self.slots.len() as u32,
            pool_in_flight: self.slots.iter().filter(|slot| slot.in_flight).count() as u32,
            readback_bytes: first.map_or(0, |slot| readback_bytes(&slot.backing, slot.size.height)),
        }
    }
}

impl Drop for Generation {
    fn drop(&mut self) {
        // A Windows slot's texture is a raw D3D12 resource adopted into wgpu:
        // dropping it calls back into the device it was adopted on, so it must
        // die first. `cx` holds the device and comes first in the field order,
        // which would destroy the device under the adopted textures — the
        // spike crashed exactly there — so the slots go first.
        self.slots.clear();
    }
}

/// The presenter and target-pool facts one stats snapshot reports.
#[derive(Clone, Copy)]
struct GenerationFacts {
    generation: u64,
    present_mode: PresentMode,
    target: PhysicalSize,
    target_bytes: u64,
    pool_slots: u32,
    pool_in_flight: u32,
    readback_bytes: u64,
}

/// Builds the stats snapshot to emit: the counters, the last completed
/// diagnostic second's timings and the live pool's presenter facts. The
/// presenter fields stay at their defaults before the first generation.
fn stats_snapshot(
    base: RenderStats,
    timings: Timings,
    facts: Option<GenerationFacts>,
) -> RenderStats {
    let mut stats = base;
    (stats.update_ms, stats.update_ms_max) = timings.update;
    (stats.encode_ms, stats.encode_ms_max) = timings.encode;
    (stats.present_ms, stats.present_ms_max) = timings.present;
    (stats.slot_cycle_ms, stats.slot_cycle_ms_max) = timings.cycle;
    if let Some(facts) = facts {
        stats.present_mode = facts.present_mode;
        stats.generation = facts.generation;
        stats.target = facts.target;
        stats.target_bytes = facts.target_bytes;
        stats.pool_slots = facts.pool_slots;
        stats.pool_in_flight = facts.pool_in_flight;
        stats.readback_bytes = facts.readback_bytes;
    }
    stats
}

/// The presenter mode a target backing implies: an IOSurface goes to Core
/// Animation; anything else is a full-frame CPU readback.
fn present_mode(backing: &TargetBacking) -> PresentMode {
    match backing {
        TargetBacking::Readback { .. } => PresentMode::Readback,
        #[cfg(target_vendor = "apple")]
        TargetBacking::Surface { .. } => PresentMode::IoSurface,
        #[cfg(target_os = "windows")]
        TargetBacking::Shared { .. } => PresentMode::SharedTexture,
    }
}

/// Whether a frame on this backing reaches the presenter without a CPU
/// copy (an Apple IOSurface; the Windows shared D3D12 texture once that
/// backing lands). Reported as `deviceReady`'s `zeroCopy`.
fn zero_copy(backing: &TargetBacking) -> bool {
    match backing {
        TargetBacking::Readback { .. } => false,
        #[cfg(target_vendor = "apple")]
        TargetBacking::Surface { .. } => true,
        #[cfg(target_os = "windows")]
        TargetBacking::Shared { .. } => true,
    }
}

/// The bytes one presented frame copies from the GPU to the CPU on this
/// backing: the whole padded target on the readback path, nothing on a
/// shared surface.
fn readback_bytes(backing: &TargetBacking, height: u32) -> u64 {
    match backing {
        TargetBacking::Readback {
            padded_bytes_per_row,
            ..
        } => u64::from(*padded_bytes_per_row) * u64::from(height),
        #[cfg(target_vendor = "apple")]
        TargetBacking::Surface { .. } => 0,
        #[cfg(target_os = "windows")]
        TargetBacking::Shared { .. } => 0,
    }
}

/// The byte count of one render target: width × height × the format's
/// texel size (0 for a format without a fixed block size; none today).
fn target_bytes(size: PhysicalSize, format: wgpu::TextureFormat) -> u64 {
    let texel = u64::from(format.block_copy_size(None).unwrap_or(0));
    u64::from(size.width) * u64::from(size.height) * texel
}

/// Whether the presenter still holds the Apple surface in `index`, so the
/// worker may not render into it again: the slot on screen and a surface
/// Core Animation reports in use are both excluded.
#[cfg(target_vendor = "apple")]
fn surface_slot_free(shown: Option<usize>, index: usize, in_use: bool) -> bool {
    shown != Some(index) && !in_use
}

/// Whether one target slot can be picked for a new frame — a slot already in
/// flight is excluded by the caller. A readback slot is free again once its
/// completion was collected (the consumer has the CPU copy); an Apple surface
/// must have left the screen, and a Windows shared slot must have been
/// consumed by the host's fence.
fn slot_available(backing: &TargetBacking, shown: Option<usize>, index: usize) -> bool {
    #[cfg(not(target_vendor = "apple"))]
    let _ = shown;
    match backing {
        TargetBacking::Readback { .. } => true,
        #[cfg(target_vendor = "apple")]
        TargetBacking::Surface { surface } => surface_slot_free(shown, index, surface.is_in_use()),
        #[cfg(target_os = "windows")]
        TargetBacking::Shared {
            pool, slot: shared, ..
        } => {
            debug_assert_eq!(index, *shared, "a pool slot sits at its own index");
            pool.slot_free(*shared)
        }
    }
}

fn readback_targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    capabilities: &TargetCapabilities,
) -> Vec<TargetSlot> {
    (0..3)
        .map(|_| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nsh-render readback target"),
                size: wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: capabilities.sample_count,
                dimension: wgpu::TextureDimension::D2,
                format: capabilities.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let padded_bytes_per_row =
                (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nsh-render readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(size.height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            TargetSlot {
                texture,
                view,
                size,
                in_flight: false,
                backing: TargetBacking::Readback {
                    buffer,
                    padded_bytes_per_row,
                },
                submitted_at: None,
                presented_at: None,
            }
        })
        .collect()
}

fn targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    capabilities: &TargetCapabilities,
    allow_shared: bool,
) -> Vec<TargetSlot> {
    #[cfg(target_os = "windows")]
    if allow_shared && let Some(slots) = shared::slots(device, size, capabilities) {
        log::info!(
            "render target presentation: shared D3D12 texture ({:?})",
            capabilities.format
        );
        return slots;
    }
    #[cfg(not(target_os = "windows"))]
    let _ = allow_shared;
    #[cfg(target_vendor = "apple")]
    if capabilities.format == wgpu::TextureFormat::Bgra8Unorm
        && let Some(slots) = surface::slots(device, size, capabilities.sample_count)
    {
        log::info!("render target presentation: IOSurface (BGRA8Unorm)");
        return slots;
    }
    log::info!(
        "render target presentation: asynchronous CPU readback ({:?})",
        capabilities.format
    );
    readback_targets(device, size, capabilities)
}

/// How many times one device generation rebuilds its shared pool after the
/// host reported its device replaced, before it settles on CPU readback.
#[cfg(target_os = "windows")]
const MAX_SHARED_RETRIES: u32 = 2;

/// One scene's render worker: owns the scene, the pending updates and the
/// current device generation, and drives recovery after a failure.
struct Worker<S> {
    /// The worker's id, for the pacing log.
    id: u64,
    scene: S,
    domain: WgpuDeviceDomain,
    rx: Receiver<Message>,
    frame_sink: FrameSink,
    event_sink: EventSink,
    options: WgpuOptions,
    diagnostics: Diagnostics,
    generation: Option<Generation>,
    /// Pending and pooled readbacks of the current device generation.
    readback: ReadbackService,
    /// The generation of the last acquired device (0 before the first).
    previous_generation: u64,
    /// The host refused the shared pool as unusable (`Unsupported`): this
    /// generation presents through CPU readback.
    #[cfg(target_os = "windows")]
    shared_unsupported: bool,
    /// Shared-pool rebuilds after the host reported its device replaced,
    /// bounded per generation.
    #[cfg(target_os = "windows")]
    shared_retries: u32,
    /// Whether the granted-target report (`targetChanged`) was emitted: it
    /// goes out once per worker, after the first successful establish —
    /// a restart grants the same capabilities, so re-reporting would be
    /// noise.
    target_reported: bool,
    /// The viewport's scale factor, re-applied to each generation's context.
    scale_factor: f32,
    /// Restarts since the last generation that reached `stable_for`.
    restart_streak: u32,
    updates: UpdateQueue,
    /// The overload episode shared with the handle.
    overload: Arc<OverloadLatch>,
    /// The worker's completed loop turns, shared with the handle.
    progress: Arc<AtomicU64>,
    size: PhysicalSize,
    continuous: bool,
    dirty: bool,
    serial: u64,
    stats: RenderStats,
    /// Whether the platform reports the viewport visible: an invisible one
    /// receives no ticks and renders nothing.
    visible: bool,
    /// The viewport's frame-rate cap from its `frameRate` prop (`None`: the
    /// domain-level `WgpuOptions::frame_rate` fallback).
    frame_rate: Option<u32>,
    /// The latest tick's timestamp, waiting to render on this turn, with
    /// the time the domain queued it.
    pending_tick: Option<(f64, Instant)>,
    /// When the last tick was received (the stall valve's clock).
    last_tick_at: Instant,
    /// The last tick's platform timestamp (the valve's synthetic `now`
    /// base).
    last_tick_now: f64,
    /// The tick time of the last render, for the frame-rate cap.
    last_render_now: Option<f64>,
    /// The effective-rate window: the tick time it started at and the
    /// frames rendered since.
    rate_start: Option<f64>,
    rate_frames: u32,
    /// The stall valve fired and logged; reset by the next real tick.
    stalled: bool,
    /// A tick's render was owed but every target slot was busy: the tick
    /// stays pending and is retried on the completion poll's cadence, so a
    /// slot freed mid-vsync is picked up at once instead of at the next
    /// tick. Cleared by the render that lands, by a hide, and on restart.
    busy_deferred: bool,
    /// The per-second pacing diagnostics window.
    pacing: Pacing,
    /// The last completed diagnostic second's timings: the stats carry
    /// this snapshot, so a mid-window frame reports the previous full
    /// second, never a partially accumulated one.
    timings: Timings,
    running: bool,
}

/// Why the worker wakes without a message: to collect a frame completion
/// (and sample slot releases), or to open the stall valve.
enum Wake {
    Completion(Instant),
    Stall(Instant),
}

impl Wake {
    fn deadline(&self) -> Instant {
        match self {
            Self::Completion(deadline) | Self::Stall(deadline) => *deadline,
        }
    }
}

/// A dirty worker whose clock stalls still renders: without this valve a
/// display link that never fires would wedge the viewport. Long enough
/// never to fire between the ticks of a healthy clock.
const STALL_AFTER: Duration = Duration::from_millis(50);

/// While a frame's completion is outstanding the worker wakes this often
/// to collect it, so a delivered frame does not wait for the next tick.
const COMPLETION_POLL: Duration = Duration::from_millis(4);

impl<S: WgpuScene> Worker<S> {
    fn new(
        id: u64,
        scene: S,
        domain: WgpuDeviceDomain,
        rx: Receiver<Message>,
        frame_sink: FrameSink,
        event_sink: EventSink,
        overload: Arc<OverloadLatch>,
    ) -> Self {
        let options = domain.options().clone();
        let updates = UpdateQueue::new(options.update_capacity.max(1));
        Self {
            id,
            scene,
            domain,
            rx,
            frame_sink,
            event_sink,
            options,
            diagnostics: Diagnostics::from_env(),
            generation: None,
            readback: ReadbackService::new(),
            previous_generation: 0,
            #[cfg(target_os = "windows")]
            shared_unsupported: false,
            #[cfg(target_os = "windows")]
            shared_retries: 0,
            target_reported: false,
            scale_factor: 1.0,
            restart_streak: 0,
            updates,
            overload,
            // Replaced by `spawn` with the handle's counter.
            progress: Arc::new(AtomicU64::new(0)),
            size: PhysicalSize::new(1, 1),
            continuous: false,
            dirty: true,
            serial: 0,
            stats: RenderStats::default(),
            visible: true,
            frame_rate: None,
            pending_tick: None,
            last_tick_at: Instant::now(),
            last_tick_now: 0.0,
            last_render_now: None,
            rate_start: None,
            rate_frames: 0,
            stalled: false,
            busy_deferred: false,
            pacing: Pacing::default(),
            timings: Timings::default(),
            running: true,
        }
    }

    fn run(&mut self) {
        if let Err(cause) = self.establish() {
            self.restart(cause);
        }
        while self.running {
            self.iterate();
        }
        if self.generation.is_some() {
            self.scene.teardown();
        }
    }

    /// Tears the scene down, acquires the domain's device — creating the next
    /// generation when the caller's is still current — and sets the scene up
    /// on the fresh context. The target pool and the completion channel are
    /// rebuilt from the new device; queued updates stay queued.
    fn establish(&mut self) -> Result<(), RenderError> {
        // The contract is `teardown` then `setup` on the fresh context: the
        // scene keeps its CPU state and rebuilds every GPU resource.
        self.scene.teardown();
        let cx = self
            .domain
            .acquire(self.previous_generation, self.event_sink.clone())?;
        self.readback.set_device(cx.device.clone());
        cx.set_scale_factor(self.scale_factor);
        self.diagnostics.setup_calls += 1;
        if self.diagnostics.force_setup_failure_at == Some(self.diagnostics.setup_calls) {
            return Err(RenderError::new(
                "ERR_NSH_RENDER_FORCED_FAILURE",
                "setup forced to fail by NSH_RENDER_FORCE_SETUP_FAILURE",
            ));
        }
        self.scene.setup(&cx)?;
        let first_generation = self.previous_generation == 0;
        self.previous_generation = cx.generation;
        let capabilities = cx.capabilities();
        // A zero-sized viewport gets no targets until it has an extent.
        let pool_size = if self.size.is_empty() {
            PhysicalSize::new(1, 1)
        } else {
            self.size
        };
        // A fresh device generation gets fresh hands: the host may
        // consume shared textures now even if it could not before.
        #[cfg(target_os = "windows")]
        {
            self.shared_unsupported = false;
            self.shared_retries = 0;
        }
        let allow_shared = {
            #[cfg(target_os = "windows")]
            {
                true
            }
            #[cfg(not(target_os = "windows"))]
            {
                false
            }
        };
        let slots = targets(&cx.device, pool_size, &capabilities, allow_shared);
        if first_generation {
            // The worker's first device: reports which backend and adapter
            // the domain granted, before the first frame's statistics. It
            // goes out after the pool is built so `zeroCopy` describes the
            // presentation path frames will actually take.
            let mut ready = json!({
                "domainId": self.domain.id(),
                "backend": cx.adapter.backend.to_str(),
                "adapter": cx.adapter.name.as_str(),
                "generation": cx.generation,
                "zeroCopy": slots
                    .first()
                    .is_some_and(|slot| zero_copy(&slot.backing)),
            });
            if let Some(luid) = cx.adapter_luid() {
                ready["adapterLuid"] = json!({ "high": luid.high, "low": luid.low });
            }
            cx.emit("deviceReady", ready);
        }
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        if !self.target_reported {
            self.target_reported = true;
            let downgrades = self.domain.target_downgrades();
            if !downgrades.is_empty() {
                cx.emit(
                    "targetChanged",
                    json!({
                        "requested": self.options.target.json(),
                        "granted": capabilities.json(),
                        "reasons": downgrades,
                    }),
                );
            }
        }
        self.generation = Some(Generation {
            cx,
            slots,
            target_bytes: target_bytes(pool_size, capabilities.format),
            shown: None,
            established: Instant::now(),
            completed_tx,
            completed,
        });
        self.dirty = true;
        // The fresh generation's slots are all free: no deferred retry.
        self.busy_deferred = false;
        // The fresh generation's first render is due at once, whatever the
        // cap bookkeeping said for the old one.
        self.last_render_now = None;
        Ok(())
    }

    /// One turn of the worker loop: finish completed frames, notice a lost
    /// or replaced device, block for a message, apply updates and — only
    /// when a tick (or the stall valve) asked for one — render one frame.
    /// Rebuilds the shared pool after the host refused it: once more as a
    /// shared pool when its device was merely in flux, then — after
    /// [`MAX_SHARED_RETRIES`] — as the portable CPU readback. Late frames of
    /// the refused pool are still on the queue, so the rebuild waits for them.
    fn maintain_shared_pool(&mut self) {
        #[cfg(target_os = "windows")]
        {
            let Some((pool, in_flight, size, capabilities)) = (|| {
                let generation = self.generation.as_ref()?;
                let pool = generation
                    .slots
                    .iter()
                    .find_map(|slot| match &slot.backing {
                        TargetBacking::Shared { pool, .. } => Some(pool.clone()),
                        _ => None,
                    })?;
                let in_flight = generation.slots.iter().any(|slot| slot.in_flight);
                let size = generation.slots.first().map_or(self.size, |slot| slot.size);
                Some((pool, in_flight, size, generation.cx.capabilities()))
            })() else {
                return;
            };
            let action = shared::pool_action(
                pool.handshake(),
                MAX_SHARED_RETRIES - self.shared_retries,
                in_flight,
            );
            let retry = match action {
                shared::PoolAction::Wait => return,
                shared::PoolAction::Retry => {
                    self.shared_retries += 1;
                    log::warn!(
                        "render worker of domain {}: rebuilding the shared texture pool after \
                         the host's device changed",
                        self.domain.id()
                    );
                    true
                }
                shared::PoolAction::Readback => {
                    self.shared_unsupported = true;
                    log::warn!(
                        "render worker of domain {}: the host cannot consume shared textures; \
                         presenting through CPU readback",
                        self.domain.id()
                    );
                    false
                }
            };
            let Some(generation) = self.generation.as_mut() else {
                return;
            };
            generation.slots = targets(&generation.cx.device, size, &capabilities, retry);
            generation.target_bytes = target_bytes(size, capabilities.format);
            self.dirty = true;
        }
    }

    fn iterate(&mut self) {
        if let Some(cause) = self.collect_completed() {
            self.restart(cause);
            return;
        }
        if let Some(cause) = self.restart_cause() {
            self.restart(cause);
            return;
        }
        self.maintain_shared_pool();
        let wake = self.wake_at();
        let message = match wake.as_ref() {
            Some(wake) => self
                .rx
                .recv_timeout(wake.deadline().saturating_duration_since(Instant::now())),
            None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match message {
            Ok(message) => self.apply_message(message),
            // A stall deadline expiring means the clock stalled. A
            // completion poll expiring means the frame is not done yet;
            // the top of the next turn collects it.
            Err(RecvTimeoutError::Timeout) => {
                if matches!(wake, Some(Wake::Stall(_))) {
                    self.stalled_tick();
                }
            }
            Err(RecvTimeoutError::Disconnected) => self.running = false,
        }
        if !self.running {
            return;
        }
        while let Ok(message) = self.rx.try_recv() {
            self.apply_message(message);
            if !self.running {
                return;
            }
        }
        if let Some(generation) = self.generation.as_ref() {
            let updates = self.updates.drain();
            if !updates.is_empty() {
                let updated_at = Instant::now();
                for update in updates {
                    if let Err(error) = self.scene.update(&generation.cx, update) {
                        (self.event_sink)(RenderEvent::Error(error));
                    }
                }
                self.pacing.update.record(updated_at.elapsed());
            }
        }
        if let Some((now, queued_at)) = self.pending_tick.take() {
            if let Some(cause) = self.render_on_tick(now, queued_at) {
                self.restart(cause);
                return;
            }
            if self.busy_deferred {
                // The tick's frame is owed but every slot was busy: keep
                // the tick pending; the completion poll retries it as soon
                // as a slot frees.
                self.pending_tick = Some((now, queued_at));
            }
        }
        // wgpu fires the device-lost callback from `poll`; polling every
        // turn keeps loss detection off the blocking path. The same poll
        // completes readback maps: their results go to the scene and may
        // make it dirty (a selection or highlight to draw).
        if let Some(generation) = self.generation.as_mut() {
            let results = self.readback.poll(&generation.cx.device);
            if !results.is_empty() {
                for result in results {
                    self.scene.readback(&generation.cx, result);
                }
                self.dirty = true;
            }
        }
        self.log_pacing();
        // One completed turn: a test's injected tick is now taken, so the
        // next tick cannot be folded into this one.
        self.progress.fetch_add(1, Ordering::Release);
    }

    /// Whether a frame's completion is still outstanding.
    fn frame_in_flight(&self) -> bool {
        self.generation
            .as_ref()
            .is_some_and(|generation| generation.slots.iter().any(|slot| slot.in_flight))
    }

    /// When the worker next wakes without a message, and why: while a
    /// frame is in flight or a busy-skipped tick's render is still owed,
    /// soon, on the completion poll's cadence; while a render is due
    /// (dirty or continuous, visible, with an extent) but the clock
    /// stalled, at the stall deadline. `None`: block until a message
    /// arrives — an idle or invisible viewport sleeps.
    fn wake_at(&self) -> Option<Wake> {
        if self.frame_in_flight() || self.retry_due() {
            return Some(Wake::Completion(Instant::now() + COMPLETION_POLL));
        }
        if self.generation.is_none()
            || !(self.dirty || self.continuous)
            || !self.visible
            || self.size.is_empty()
        {
            return None;
        }
        Some(Wake::Stall(self.last_tick_at + self.stall_after()))
    }

    /// Whether a busy-skipped tick's render is still owed: retried on the
    /// completion poll's cadence, but only while the viewport can show it
    /// — a hidden or zero-sized viewport sleeps instead of polling.
    fn retry_due(&self) -> bool {
        self.busy_deferred && self.visible && !self.size.is_empty()
    }

    /// Logs the last diagnostic second's pacing counters and phase timings
    /// and opens a fresh window; silent while nothing ticked or rendered.
    /// One `info` line per worker per second, so it shows at `-v` and is
    /// otherwise free. The timings snapshot the stats carry is taken here,
    /// from the same consumed window, so the log and the stats always
    /// describe the same second.
    fn log_pacing(&mut self) {
        let now = Instant::now();
        let Some(started) = self.pacing.started else {
            self.pacing.started = Some(now);
            return;
        };
        if now.duration_since(started) < Duration::from_secs(1) {
            return;
        }
        let pacing = std::mem::take(&mut self.pacing);
        // A consumed window replaces the snapshot even when it was idle:
        // a second without renders zeroes the timings, as the measured
        // rate decays to zero.
        self.timings = Timings {
            update: pacing.update.read(),
            encode: pacing.encode.read(),
            present: pacing.present.read(),
            cycle: pacing.cycle.read(),
        };
        if pacing.ticks == 0 && pacing.rendered == 0 && pacing.displayed == 0 {
            return;
        }
        let facts = self.generation.as_ref().map(Generation::facts);
        let (update, update_max) = (self.timings.update.0, self.timings.update.1);
        let (encode, encode_max) = (self.timings.encode.0, self.timings.encode.1);
        let (present, present_max) = (self.timings.present.0, self.timings.present.1);
        let (tick_to_render, tick_to_render_max) = pacing.tick_to_render.read();
        let (submit_to_callback, submit_to_callback_max) = pacing.submit_to_callback.read();
        let (callback_to_collect, callback_to_collect_max) = pacing.callback_to_collect.read();
        let (collect_to_present, collect_to_present_max) = pacing.collect_to_present.read();
        let (present_to_free, present_to_free_max) = pacing.present_to_free.read();
        let (cycle, cycle_max) = (self.timings.cycle.0, self.timings.cycle.1);
        log::info!(
            "render worker {} of domain {} pacing: {}x{}, {} ticks, {} rendered, {} displayed; \
            presenter {:?}, pool {} slots, {} in flight; \
            skips {} invisible, {} capped, {} busy (slots: {} in flight, {} shown, {} in use); \
            ms avg (max, n): update {update:.2} ({update_max:.2}), \
            encode {encode:.2} ({encode_max:.2}), \
            tick→render {tick_to_render:.2} ({tick_to_render_max:.2}), \
            submit→done {submit_to_callback:.2} ({submit_to_callback_max:.2}), \
            done→collect {callback_to_collect:.2} ({callback_to_collect_max:.2}), \
            collect→present {collect_to_present:.2} ({collect_to_present_max:.2}), \
            present {present:.2} ({present_max:.2}), \
            present→free {present_to_free:.2} ({present_to_free_max:.2}, {}), \
            submit→free {cycle:.2} ({cycle_max:.2}, {})",
            self.id,
            self.domain.id(),
            self.size.width,
            self.size.height,
            pacing.ticks,
            pacing.rendered,
            pacing.displayed,
            facts.map_or(PresentMode::default(), |facts| facts.present_mode),
            facts.map_or(0, |facts| facts.pool_slots),
            facts.map_or(0, |facts| facts.pool_in_flight),
            pacing.skipped_invisible,
            pacing.skipped_capped,
            pacing.skipped_busy,
            pacing.busy_in_flight,
            pacing.busy_shown,
            pacing.busy_in_use,
            pacing.present_to_free.count,
            pacing.cycle.count,
        );
    }

    /// How long a due render waits for a tick before the stall valve
    /// opens: long enough never to fire between the ticks a healthy clock
    /// sends — a capped clock ticks slower — and short enough to unwedge a
    /// stalled one.
    fn stall_after(&self) -> Duration {
        match self.effective_frame_rate() {
            Some(rate) => Duration::from_secs_f64(2.0 / f64::from(rate)).max(STALL_AFTER),
            None => STALL_AFTER,
        }
    }

    /// The stall valve: a render was due but no tick arrived for
    /// `stall_after` — the display link never fired. Render anyway and log
    /// once per stall, so a dead clock cannot wedge the viewport. The
    /// valve re-arms itself: a continuous worker on a dead clock renders
    /// at the valve's pace instead of spinning.
    fn stalled_tick(&mut self) {
        if !self.stalled {
            log::warn!(
                "render worker of domain {} received no tick for {:?} with a frame due; rendering anyway (the platform clock stalled?)",
                self.domain.id(),
                self.stall_after(),
            );
            self.stalled = true;
        }
        let now = self.clock_now();
        self.last_tick_at = Instant::now();
        self.pending_tick = Some((now, Instant::now()));
    }

    /// The clock's time now: the last tick's timestamp advanced by the
    /// wall time since it arrived (used only when no tick is arriving).
    fn clock_now(&self) -> f64 {
        self.last_tick_now + self.last_tick_at.elapsed().as_secs_f64()
    }

    /// The viewport's effective frame-rate cap: its own `frameRate` prop,
    /// else the domain-level fallback.
    fn effective_frame_rate(&self) -> Option<u32> {
        self.frame_rate.or(self.options.frame_rate)
    }

    /// Emits a stats snapshot: the counters, the last completed diagnostic
    /// second's timings and the live pool's presenter facts.
    fn emit_stats(&self) {
        let stats = stats_snapshot(
            self.stats,
            self.timings,
            self.generation.as_ref().map(Generation::facts),
        );
        (self.event_sink)(RenderEvent::Stats(stats));
    }

    /// A lost device, a domain device replaced by another scene, or `None`
    /// when the current generation is healthy.
    fn restart_cause(&self) -> Option<RenderError> {
        let generation = self.generation.as_ref()?;
        let number = generation.cx.generation;
        if self.domain.device_lost_since(number) {
            let message = self.domain.lost_details(number).map_or_else(
                || "the GPU device was lost".to_owned(),
                |notice| {
                    format!(
                        "the GPU device was lost ({:?}): {}",
                        notice.reason, notice.message
                    )
                },
            );
            return Some(RenderError::new("ERR_NSH_RENDER_DEVICE_LOST", message));
        }
        if self.domain.current_generation() != number {
            return Some(RenderError::new(
                "ERR_NSH_RENDER_DEVICE_LOST",
                "the shared device was replaced by another scene in this domain",
            ));
        }
        None
    }

    /// Bounds the restart budget, then runs one recovery episode. A
    /// generation that died before `stable_for` counts against the budget, so
    /// a device dying right after every recovery stops the worker with one
    /// terminal error instead of spinning.
    fn restart(&mut self, cause: RenderError) {
        let stable = self.generation.as_ref().is_some_and(|generation| {
            generation.established.elapsed() >= self.options.recovery.stable_for()
        });
        self.restart_streak = if stable { 1 } else { self.restart_streak + 1 };
        if self.restart_streak > self.options.recovery.max_attempts {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                "ERR_NSH_RENDER_RECOVERY_EXHAUSTED",
                format!(
                    "the device restarted {} times without a stable generation; giving up; last failure: {cause}",
                    self.restart_streak
                ),
            )));
            self.running = false;
            return;
        }
        if !self.recover(cause) {
            self.running = false;
        }
    }

    /// One recovery episode: report the cause, drop the old generation, then
    /// retry `establish` with exponential backoff until it succeeds, the
    /// attempts run out, or the worker is asked to stop. Returns false when
    /// the worker must stop.
    fn recover(&mut self, cause: RenderError) -> bool {
        let restarting = self.generation.is_some();
        log::warn!(
            "render worker of domain {} restarting: {cause}",
            self.domain.id()
        );
        (self.event_sink)(RenderEvent::Error(cause.clone()));
        // Dropping the generation drops the target pool and the completion
        // channel: in-flight callbacks of the dead device go nowhere. Its
        // pending readbacks and their staging buffers go with it: a buffer
        // of the old device must never be reused on the new one, and a
        // result of the old generation is never delivered.
        if let Some(generation) = self.generation.take() {
            self.readback.drop_generation(generation.cx.generation);
        }
        let recovery = self.options.recovery;
        let mut attempt = 0;
        loop {
            if attempt > 0 && !self.wait(recovery.backoff(attempt + 1)) {
                return false;
            }
            attempt += 1;
            match self.establish() {
                Ok(()) => {
                    if restarting {
                        (self.event_sink)(RenderEvent::Business {
                            name: "deviceRecovered".into(),
                            data: json!({
                                "generation": self.previous_generation,
                                "attempts": attempt,
                                "cause": cause.code,
                            }),
                        });
                    }
                    return true;
                }
                Err(error) => {
                    log::warn!(
                        "recovery attempt {attempt}/{} failed: {error}",
                        recovery.max_attempts
                    );
                    if attempt >= recovery.max_attempts {
                        (self.event_sink)(RenderEvent::Error(RenderError::new(
                            "ERR_NSH_RENDER_RECOVERY_EXHAUSTED",
                            format!(
                                "device recovery gave up after {attempt} attempts; last failure: {error}"
                            ),
                        )));
                        return false;
                    }
                }
            }
        }
    }

    /// Waits out one backoff step while keeping messages flowing, so resizes
    /// and updates arriving during recovery are neither lost nor reordered.
    /// Returns false when shutdown was requested.
    fn wait(&mut self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        loop {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            match self.rx.recv_timeout(remaining) {
                Ok(message) => self.apply_message(message),
                Err(RecvTimeoutError::Timeout) => return true,
                Err(RecvTimeoutError::Disconnected) => self.running = false,
            }
            if !self.running {
                return false;
            }
        }
    }

    fn apply_message(&mut self, message: Message) {
        match message {
            Message::Update(update) => {
                if self.dirty {
                    self.stats.coalesced += 1;
                }
                match self.updates.push(update) {
                    Ok(()) => {
                        if let Some(dropped) = self.overload.note_delivery() {
                            emit_overload_recovered(&self.event_sink, dropped);
                        }
                    }
                    // One error per overload episode; the rest only count.
                    Err(error) => {
                        if self.overload.note_drop() == 1 {
                            (self.event_sink)(RenderEvent::Error(RenderError::new(
                                error.code,
                                format!(
                                    "{}; further drops are counted, the last valid frame stays \
                                    on screen, and the application should resend its state or \
                                    call reset when overloadRecovered reports the total",
                                    error.message
                                ),
                            )));
                        }
                    }
                }
                self.dirty = true;
            }
            Message::Resize(next) => {
                if self.size != next {
                    if self.dirty {
                        self.stats.coalesced += 1;
                    }
                    self.size = next;
                    self.dirty = true;
                }
            }
            Message::Continuous(next) => {
                self.continuous = next;
                self.dirty = true;
            }
            Message::Tick {
                now,
                interval,
                queued_at,
            } => {
                self.stalled = false;
                self.last_tick_at = Instant::now();
                self.last_tick_now = now;
                self.stats.ticks += 1;
                self.stats.tick_timestamp = now;
                self.stats.tick_interval = interval;
                self.pacing.ticks += 1;
                // A tick queued behind an unrendered one is folded into it:
                // the turn renders at most one frame, at the latest tick's
                // time.
                self.pending_tick = Some((now, queued_at));
                // A second of ticks closes the rate window, also for an
                // idle viewport, whose rate decays to zero.
                if let Some(start) = self.rate_start
                    && now - start >= 1.0
                {
                    self.stats.effective_rate = self.rate_frames as f32 / (now - start) as f32;
                    self.rate_start = Some(now);
                    self.rate_frames = 0;
                    self.emit_stats();
                }
            }
            Message::Visible(visible) => {
                if self.visible != visible {
                    self.visible = visible;
                    if visible {
                        // The first tick after the viewport shows renders.
                        self.dirty = true;
                        self.last_tick_at = Instant::now();
                    } else {
                        // A hidden viewport owes no retries and never polls.
                        self.busy_deferred = false;
                    }
                }
            }
            Message::FrameRate(frame_rate) => {
                self.frame_rate = frame_rate;
            }
            Message::ScaleFactor(scale_factor) => {
                self.scale_factor = scale_factor;
                if let Some(generation) = self.generation.as_ref() {
                    generation.cx.set_scale_factor(scale_factor);
                }
            }
            // A blocked worker runs one turn anyway: the housekeeping at
            // its top notices the lost or replaced device the wake
            // announces, and recovery starts while the viewport is hidden.
            Message::Wake => {}
            // The application dropped its state or asked to start over:
            // pending updates predate the reset and are stale by definition,
            // and the overload episode (whose drops the resend will repair)
            // is forgotten. The scene forgets its derived CPU state and the
            // application resends its props; GPU resources are not rebuilt —
            // that is teardown/setup's job, on device recovery.
            Message::Reset => {
                self.updates.clear();
                self.overload.clear();
                if let Some(generation) = self.generation.as_ref() {
                    self.scene.reset(&generation.cx);
                }
                self.dirty = true;
            }
            Message::Shutdown => self.running = false,
        }
    }

    /// Delivers completed frames of the current generation and returns the
    /// restart cause when a frame completion failed.
    fn collect_completed(&mut self) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        let mut cause = None;
        while let Ok((index, serial, callback_at, result)) = generation.completed.try_recv() {
            let collected_at = Instant::now();
            // The stats facts for this completion: computed with its slot
            // still counted in flight, corrected below once it is freed.
            let mut facts = generation.facts();
            let Some(slot) = generation.slots.get_mut(index) else {
                continue;
            };
            slot.in_flight = false;
            facts.pool_in_flight = facts.pool_in_flight.saturating_sub(1);
            let submitted_at = slot.submitted_at;
            if let Some(submitted_at) = submitted_at {
                self.pacing
                    .submit_to_callback
                    .record(callback_at.saturating_duration_since(submitted_at));
                self.pacing
                    .callback_to_collect
                    .record(collected_at.saturating_duration_since(callback_at));
            }
            match result {
                Ok(()) => match &slot.backing {
                    TargetBacking::Readback {
                        buffer,
                        padded_bytes_per_row,
                    } => {
                        let mapped = buffer.slice(..).get_mapped_range();
                        let frame_size = slot.size;
                        let mut pixels =
                            vec![0_u8; (frame_size.width * frame_size.height * 4) as usize];
                        let tight = (frame_size.width * 4) as usize;
                        for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                            let start = row * *padded_bytes_per_row as usize;
                            target.copy_from_slice(&mapped[start..start + tight]);
                        }
                        drop(mapped);
                        buffer.unmap();
                        if generation.cx.target_format() == wgpu::TextureFormat::Bgra8Unorm {
                            for pixel in pixels.as_chunks_mut::<4>().0 {
                                pixel.swap(0, 2);
                            }
                        }
                        (self.frame_sink)(WgpuFrame::Readback(RenderFrame {
                            pixels,
                            size: frame_size,
                            serial,
                            generation: generation.cx.generation,
                        }));
                        if let Some(submitted_at) = submitted_at {
                            self.pacing.present.record(submitted_at.elapsed());
                        }
                        self.pacing
                            .collect_to_present
                            .record(collected_at.elapsed());
                        self.stats.displayed += 1;
                        self.pacing.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                            self.stats,
                            self.timings,
                            Some(facts),
                        )));
                    }
                    #[cfg(target_vendor = "apple")]
                    TargetBacking::Surface { surface } => {
                        (self.frame_sink)(WgpuFrame::Surface {
                            surface: SharedIOSurface(surface.clone()),
                            size: slot.size,
                            serial,
                            generation: generation.cx.generation,
                        });
                        let presented_at = Instant::now();
                        if let Some(submitted_at) = submitted_at {
                            self.pacing
                                .present
                                .record(presented_at.saturating_duration_since(submitted_at));
                        }
                        self.pacing
                            .collect_to_present
                            .record(presented_at.saturating_duration_since(collected_at));
                        slot.presented_at = Some(presented_at);
                        generation.shown = Some(index);
                        self.stats.displayed += 1;
                        self.pacing.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                            self.stats,
                            self.timings,
                            Some(facts),
                        )));
                    }
                    #[cfg(target_os = "windows")]
                    TargetBacking::Shared {
                        pool, slot: shared, ..
                    } => {
                        (self.frame_sink)(WgpuFrame::Shared {
                            pool: pool.clone(),
                            slot: *shared,
                            value: pool.slot_value(*shared),
                            size: slot.size,
                            serial,
                            generation: generation.cx.generation,
                        });
                        let presented_at = Instant::now();
                        if let Some(submitted_at) = submitted_at {
                            self.pacing
                                .present
                                .record(presented_at.saturating_duration_since(submitted_at));
                        }
                        self.pacing
                            .collect_to_present
                            .record(presented_at.saturating_duration_since(collected_at));
                        slot.presented_at = Some(presented_at);
                        self.stats.displayed += 1;
                        self.pacing.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                            self.stats,
                            self.timings,
                            Some(facts),
                        )));
                    }
                },
                Err(error) => {
                    // No buffer.unmap() here: a failed completion means the
                    // device is gone and may already have destroyed the
                    // buffer — unmapping a destroyed buffer is a fatal
                    // validation error on D3D12. The restart below drops the
                    // whole generation, slots and buffers included.
                    if cause.is_none() {
                        cause = Some(RenderError::new(
                            "ERR_NSH_RENDER_DEVICE_LOST",
                            format!("frame completion failed: {error}"),
                        ));
                    } else {
                        log::warn!(
                            "another frame completion failed during the same restart: {error}"
                        );
                    }
                }
            }
        }
        cause
    }

    /// Renders and submits one frame for the tick at `now` (queued at
    /// `queued_at`), and returns the restart cause when the scene's `render`
    /// failed. A tick produces
    /// nothing — counted in the statistics — while the viewport is
    /// invisible or zero-sized (`skipped_invisible`), while the frame-rate
    /// cap holds a render back (`skipped_capped`), and while every target
    /// slot is still in flight (`skipped_busy`). A tick with nothing to
    /// draw (on-demand and clean) passes quietly.
    fn render_on_tick(&mut self, now: f64, queued_at: Instant) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        if !self.visible || self.size.is_empty() {
            self.stats.skipped_invisible += 1;
            self.pacing.skipped_invisible += 1;
            return None;
        }
        let max_size = generation.cx.capabilities().max_size;
        if self.size.width > max_size || self.size.height > max_size {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                "ERR_NSH_QUOTA_EXCEEDED",
                format!(
                    "render target {}x{} exceeds the configured quota",
                    self.size.width, self.size.height
                ),
            )));
            self.dirty = false;
            return None;
        }
        if !self.size.is_empty()
            && generation
                .slots
                .first()
                .is_some_and(|slot| slot.size != self.size)
            && generation.slots.iter().all(|slot| !slot.in_flight)
        {
            let capabilities = generation.cx.capabilities();
            let allow_shared = {
                #[cfg(target_os = "windows")]
                {
                    !self.shared_unsupported
                }
                #[cfg(not(target_os = "windows"))]
                {
                    false
                }
            };
            generation.slots = targets(
                &generation.cx.device,
                self.size,
                &capabilities,
                allow_shared,
            );
            generation.target_bytes = target_bytes(self.size, capabilities.format);
            generation.shown = None;
            self.dirty = true;
        }

        if !(self.dirty || self.continuous) {
            return None;
        }
        // `self.frame_rate`/`self.options` are read as fields: `generation`
        // borrows `self.generation` mutably for the rest of this method.
        let cap = self.frame_rate.or(self.options.frame_rate);
        if let Some(cap) = cap {
            let due = self
                .last_render_now
                .is_none_or(|last| now + 0.0001 >= last + 1.0 / f64::from(cap));
            if !due {
                self.stats.skipped_capped += 1;
                self.pacing.skipped_capped += 1;
                return None;
            }
        }
        self.pacing.tick_to_render.record(queued_at.elapsed());
        let free = generation
            .slots
            .iter()
            .enumerate()
            .position(|(index, slot)| {
                !slot.in_flight && slot_available(&slot.backing, generation.shown, index)
            });
        let Some(index) = free else {
            self.stats.skipped_busy += 1;
            self.pacing.skipped_busy += 1;
            for (index, slot) in generation.slots.iter().enumerate() {
                if slot.in_flight {
                    self.pacing.busy_in_flight += 1;
                } else if generation.shown == Some(index) {
                    self.pacing.busy_shown += 1;
                } else {
                    self.pacing.busy_in_use += 1;
                }
            }
            // The tick's frame is owed: retry on the completion poll's
            // cadence, so a slot freed mid-vsync is picked up at once
            // instead of idling until the next tick.
            self.busy_deferred = true;
            self.dirty = true;
            return None;
        };
        let slot = &mut generation.slots[index];
        // The GPU must not overwrite a texture the host still shows. The
        // selection above already ruled that out on the CPU side; the queue
        // wait states it for the frame itself, and is already satisfied
        // whenever the slot passed `slot_free`.
        #[cfg(target_os = "windows")]
        if let TargetBacking::Shared {
            pool, slot: shared, ..
        } = &slot.backing
            && let Err(error) = pool.wait_consumed(*shared)
        {
            log::warn!(
                "render worker of domain {}: cannot wait for the host's frame: {error}",
                self.domain.id()
            );
        }
        // The slot's previous frame left the pool: how long the display
        // side held it (present → reusable) is the retention the pool
        // actually waits on, and completing the slot's cycle
        // (submit → reusable) is what throttles it.
        if let Some(presented_at) = slot.presented_at {
            self.pacing.present_to_free.record(presented_at.elapsed());
        }
        if let Some(submitted_at) = slot.submitted_at {
            self.pacing.cycle.record(submitted_at.elapsed());
        }
        self.serial += 1;
        let serial = self.serial;
        let mut encoder =
            generation
                .cx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nsh-render frame"),
                });
        let mut target = WgpuTarget {
            view: &slot.view,
            encoder: &mut encoder,
            size: self.size,
            format: generation.cx.target_format(),
            serial,
            now: Instant::now(),
            readback: &mut self.readback,
            generation: generation.cx.generation,
            events: &self.event_sink,
        };
        let encode_at = Instant::now();
        if let Err(error) = self.scene.render(&generation.cx, &mut target) {
            return Some(error);
        }
        if let TargetBacking::Readback {
            buffer,
            padded_bytes_per_row,
        } = &slot.backing
        {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(*padded_bytes_per_row),
                        rows_per_image: Some(self.size.height),
                    },
                },
                wgpu::Extent3d {
                    width: self.size.width,
                    height: self.size.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        #[cfg(target_os = "windows")]
        if let TargetBacking::Shared {
            copy_target: Some(shared),
            ..
        } = &slot.backing
        {
            // The driver refused a shareable render target: the frame was
            // rendered privately and is copied into the shared texture in the
            // same submission.
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: shared,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: self.size.width,
                    height: self.size.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        let finished = encoder.finish();
        self.pacing.encode.record(encode_at.elapsed());
        generation.cx.queue.submit([finished]);
        // The frame is on the queue: the readback copies it carries can be
        // mapped now (wgpu refuses to submit a command buffer that uses a
        // buffer with a pending map).
        self.readback.submit();
        // The frame's fence value follows its submission on the same queue,
        // so a presenter that waits on it sees the frame's writes.
        #[cfg(target_os = "windows")]
        if let TargetBacking::Shared {
            pool, slot: shared, ..
        } = &slot.backing
        {
            let value = pool.next_value();
            pool.set_slot_value(*shared, value);
            if let Err(error) = pool.signal_produced(value) {
                return Some(RenderError::new(
                    "ERR_NSH_RENDER_DEVICE_LOST",
                    format!("cannot signal the shared frame's fence: {error}"),
                ));
            }
        }
        slot.in_flight = true;
        slot.submitted_at = Some(Instant::now());
        slot.presented_at = None;
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.pacing.rendered += 1;
        self.busy_deferred = false;
        self.last_render_now = Some(now);
        self.rate_frames += 1;
        if self.rate_start.is_none() {
            self.rate_start = Some(now);
        }
        self.dirty = false;
        if !self.diagnostics.forced_loss_fired
            && self.diagnostics.force_device_lost_at == Some(serial)
        {
            self.diagnostics.forced_loss_fired = true;
            log::warn!("NSH_RENDER_FORCE_DEVICE_LOST: destroying the device at frame {serial}");
            generation.cx.device.destroy();
        }
        let mapped = generation.completed_tx.clone();
        match &slot.backing {
            TargetBacking::Readback { buffer, .. } => {
                buffer
                    .slice(..)
                    .map_async(wgpu::MapMode::Read, move |result| {
                        let _ = mapped.send((
                            index,
                            serial,
                            Instant::now(),
                            result.map_err(|error| error.to_string()),
                        ));
                    });
            }
            #[cfg(target_vendor = "apple")]
            TargetBacking::Surface { .. } => {
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, serial, Instant::now(), Ok(())));
                });
            }
            #[cfg(target_os = "windows")]
            TargetBacking::Shared { .. } => {
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, serial, Instant::now(), Ok(())));
                });
            }
        }
        self.emit_stats();
        None
    }
}

#[cfg(all(test, target_vendor = "apple"))]
mod tests {
    use super::*;

    #[test]
    fn metal_targets_use_iosurfaces_without_readback_buffers() {
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.acquire(0, events).expect("Metal test device");
        assert_eq!(cx.target_format(), wgpu::TextureFormat::Bgra8Unorm);
        let slots = targets(
            &cx.device,
            PhysicalSize::new(64, 32),
            &cx.capabilities(),
            false,
        );
        assert_eq!(slots.len(), 3);
        assert!(slots.iter().all(|slot| {
            matches!(slot.backing, TargetBacking::Surface { .. }) && !slot.in_flight
        }));
    }

    #[test]
    fn present_mode_maps_both_backings() {
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.acquire(0, events).expect("Metal test device");
        // The readback backing: a staging buffer and its padded row.
        let buffer = cx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test readback"),
            size: 256 * 64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let readback = TargetBacking::Readback {
            buffer,
            padded_bytes_per_row: 256,
        };
        assert_eq!(present_mode(&readback), PresentMode::Readback);
        assert_eq!(readback_bytes(&readback, 64), 256 * 64);
        let slots =
            surface::slots(&cx.device, PhysicalSize::new(64, 64), 1).expect("IOSurface slots");
        assert!(slots.iter().all(|slot| {
            present_mode(&slot.backing) == PresentMode::IoSurface
                && readback_bytes(&slot.backing, slot.size.height) == 0
        }));
    }

    #[test]
    fn readback_facts_report_the_copied_bytes() {
        // The readback presenter cannot be forced on the test device (its
        // IOSurface allocation does not fail), so the facts of a hand-built
        // readback pool stand in for the live fallback: a frame on that
        // path copies the whole padded target, never zero bytes.
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.acquire(0, events).expect("Metal test device");
        let capabilities = cx.capabilities();
        let size = PhysicalSize::new(64, 64);
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        let generation = Generation {
            target_bytes: target_bytes(size, capabilities.format),
            slots: readback_targets(&cx.device, size, &capabilities),
            cx,
            shown: None,
            established: Instant::now(),
            completed_tx,
            completed,
        };
        let facts = generation.facts();
        assert_eq!(facts.present_mode, PresentMode::Readback);
        assert_eq!(facts.target, size);
        assert_eq!(facts.target_bytes, 64 * 64 * 4);
        assert_eq!(facts.pool_slots, 3);
        assert_eq!(facts.pool_in_flight, 0);
        // 64 texels × 4 bytes is already row-aligned: no padding.
        assert_eq!(facts.readback_bytes, 64 * 64 * 4);
    }

    #[test]
    fn stats_snapshot_combines_counters_timings_and_facts() {
        let base = RenderStats {
            submitted: 7,
            ..RenderStats::default()
        };
        let timings = Timings {
            update: (1.0, 2.0),
            encode: (3.0, 4.0),
            present: (5.0, 6.0),
            cycle: (7.0, 8.0),
        };
        let facts = GenerationFacts {
            generation: 2,
            present_mode: PresentMode::Readback,
            target: PhysicalSize::new(32, 16),
            target_bytes: 32 * 16 * 4,
            pool_slots: 3,
            pool_in_flight: 1,
            readback_bytes: 32 * 16 * 4,
        };
        let stats = stats_snapshot(base, timings, Some(facts));
        assert_eq!(stats.submitted, 7);
        assert_eq!((stats.update_ms, stats.update_ms_max), (1.0, 2.0));
        assert_eq!((stats.encode_ms, stats.encode_ms_max), (3.0, 4.0));
        assert_eq!((stats.present_ms, stats.present_ms_max), (5.0, 6.0));
        assert_eq!((stats.slot_cycle_ms, stats.slot_cycle_ms_max), (7.0, 8.0));
        assert_eq!(stats.present_mode, PresentMode::Readback);
        assert_eq!(stats.generation, 2);
        assert_eq!(stats.target, PhysicalSize::new(32, 16));
        assert_eq!(stats.target_bytes, 32 * 16 * 4);
        assert_eq!(stats.pool_slots, 3);
        assert_eq!(stats.pool_in_flight, 1);
        assert_eq!(stats.readback_bytes, 32 * 16 * 4);
        // Without a generation the counters and timings still apply.
        let stats = stats_snapshot(base, timings, None);
        assert_eq!(stats.generation, 0);
        assert_eq!(stats.update_ms, 1.0);
    }
}

/// Characterization tests: what the current code observably does, pinned
/// before the refactor moves the structures that do it. The Windows-only
/// halves (the adopted D3D12 textures' destruction, the shared-pool
/// fallback) are pinned through the platform-neutral rules and declarations
/// they rely on; `scripts/verify.sh` checks the Windows build, and a Windows
/// machine runs the same tests.
#[cfg(all(test, target_vendor = "apple"))]
mod characterization_tests {
    use super::*;

    fn test_context() -> WgpuContext {
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        domain.acquire(0, events).expect("Metal test device")
    }

    #[test]
    fn an_apple_surface_is_not_reused_while_it_is_on_screen_or_in_use() {
        // The reuse rule the worker's slot selection applies: the slot on
        // screen and a surface the display side reports in use are held.
        assert!(surface_slot_free(None, 0, false));
        assert!(!surface_slot_free(Some(0), 0, false));
        assert!(surface_slot_free(Some(1), 0, false));
        assert!(!surface_slot_free(None, 0, true));
        assert!(!surface_slot_free(Some(0), 0, true));

        let cx = test_context();
        let slots = surface::slots(&cx.device, PhysicalSize::new(64, 64), 1)
            .expect("IOSurface slots on the test device");
        assert_eq!(slots.len(), 3);
        let addresses: Vec<*const IOSurfaceRef> = slots
            .iter()
            .map(|slot| match &slot.backing {
                TargetBacking::Surface { surface } => &**surface as *const IOSurfaceRef,
                _ => panic!("the Metal test device presents through IOSurfaces"),
            })
            .collect();
        for (window, pair) in addresses.windows(2).enumerate() {
            assert_ne!(pair[0], pair[1], "slot {} is a surface of its own", window);
        }
        for (index, slot) in slots.iter().enumerate() {
            assert!(slot_available(&slot.backing, None, index));
            assert!(
                !slot_available(&slot.backing, Some(index), index),
                "the slot on screen is never rendered into"
            );
            let other = (index + 1) % slots.len();
            assert!(
                slot_available(&slot.backing, Some(other), index),
                "another slot on screen does not hold this one"
            );
        }
    }

    #[test]
    fn a_readback_slot_is_free_again_as_soon_as_its_frame_was_collected() {
        let cx = test_context();
        let slots = readback_targets(&cx.device, PhysicalSize::new(64, 64), &cx.capabilities());
        assert_eq!(slots.len(), 3);
        for (index, slot) in slots.iter().enumerate() {
            // The CPU has the frame once the completion was collected, so
            // being the slot handed to the presenter does not hold it.
            assert!(slot_available(&slot.backing, Some(index), index));
        }
    }

    #[test]
    fn the_presenter_falls_back_from_iosurfaces_to_cpu_readback() {
        let cx = test_context();
        let capabilities = cx.capabilities();
        let size = PhysicalSize::new(64, 32);
        // The Apple presenter's ladder: an IOSurface first, whether or not a
        // shared texture was ever allowed on this platform.
        for allow_shared in [false, true] {
            let slots = targets(&cx.device, size, &capabilities, allow_shared);
            assert!(
                slots
                    .iter()
                    .all(|slot| matches!(slot.backing, TargetBacking::Surface { .. }))
            );
            assert_eq!(present_mode(&slots[0].backing), PresentMode::IoSurface);
            assert!(zero_copy(&slots[0].backing));
            assert_eq!(readback_bytes(&slots[0].backing, size.height), 0);
        }
        // A format the IOSurface path cannot present — the RGBA8 one a
        // non-Apple device grants — settles on the CPU readback pool.
        let mut readback_capabilities = capabilities;
        readback_capabilities.format = wgpu::TextureFormat::Rgba8Unorm;
        let slots = targets(&cx.device, size, &readback_capabilities, false);
        assert!(
            slots
                .iter()
                .all(|slot| matches!(slot.backing, TargetBacking::Readback { .. }))
        );
        assert_eq!(present_mode(&slots[0].backing), PresentMode::Readback);
        assert!(!zero_copy(&slots[0].backing));
        let padded_bytes_per_row =
            (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        assert_eq!(
            readback_bytes(&slots[0].backing, size.height),
            u64::from(padded_bytes_per_row) * u64::from(size.height)
        );
        // The pool facts describe that same fallback.
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        let generation = Generation {
            cx,
            slots,
            target_bytes: target_bytes(size, readback_capabilities.format),
            shown: None,
            established: Instant::now(),
            completed_tx,
            completed,
        };
        let facts = generation.facts();
        assert_eq!(facts.present_mode, PresentMode::Readback);
        assert_eq!(facts.target, size);
        assert_eq!(facts.pool_slots, 3);
        assert_eq!(facts.pool_in_flight, 0);
        assert_eq!(
            facts.readback_bytes,
            u64::from(padded_bytes_per_row) * u64::from(size.height)
        );
    }
}

/// The Windows half of the destruction-order characterization: a shared
/// slot's texture is a raw D3D12 resource adopted into wgpu, so it must die
/// before the device it was adopted on. `Generation` declares `cx` first and
/// relies on its explicit `Drop` clearing the slots; dropping a real
/// generation with adopted textures is the observable behavior that pins it.
/// The test runs on a Windows machine (`scripts/verify.sh` only compiles it
/// here).
#[cfg(all(test, target_os = "windows"))]
mod destruction_order_tests {
    use super::*;

    #[test]
    fn dropping_a_generation_releases_adopted_textures_before_the_device() {
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        let events: EventSink = Arc::new(|_| {});
        let cx = domain.acquire(0, events).expect("a D3D12 test device");
        let size = PhysicalSize::new(64, 64);
        let capabilities = cx.capabilities();
        let slots = shared::slots(&cx.device, size, &capabilities)
            .expect("shared texture slots on a D3D12 test device");
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        let generation = Generation {
            cx,
            slots,
            target_bytes: target_bytes(size, capabilities.format),
            shown: None,
            established: Instant::now(),
            completed_tx,
            completed,
        };
        // A device destroyed under its adopted textures crashes; a clean
        // drop here is the behavior the refactor must preserve.
        drop(generation);
    }
}

#[cfg(test)]
mod recovery_tests {
    use std::{
        sync::{
            Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::Instant,
    };

    use super::*;

    /// A scene that renders nothing (the untouched target still presents) and
    /// records what the worker did: setups, teardowns, applied updates and
    /// whether the scene object was dropped. Test knobs force a real device
    /// loss (`destroy_at_serial`) and failing `setup` calls
    /// (`fail_setup_from`/`fail_setup_count`) without any global state.
    struct TestScene {
        updates: Arc<Mutex<Vec<u64>>>,
        setup_calls: Arc<AtomicUsize>,
        teardowns: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        destroy_at_serial: Option<u64>,
        fail_setup_from: usize,
        fail_setup_count: usize,
    }

    impl WgpuScene for TestScene {
        fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
            let call = self.setup_calls.fetch_add(1, Ordering::SeqCst) + 1;
            if self.fail_setup_from > 0
                && call >= self.fail_setup_from
                && call < self.fail_setup_from.saturating_add(self.fail_setup_count)
            {
                return Err(RenderError::invalid(format!("forced setup failure {call}")));
            }
            cx.emit("deviceReady", json!({ "generation": cx.generation }));
            Ok(())
        }

        fn update(&mut self, _cx: &WgpuContext, update: SceneUpdate) -> Result<(), RenderError> {
            if let SceneUpdate::Command { args, .. } = update {
                self.updates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(args.as_u64().expect("a sequence number"));
            }
            Ok(())
        }

        fn render(
            &mut self,
            cx: &WgpuContext,
            target: &mut WgpuTarget<'_>,
        ) -> Result<(), RenderError> {
            if self.destroy_at_serial == Some(target.serial) {
                cx.device.destroy();
            }
            Ok(())
        }

        fn teardown(&mut self) {
            self.teardowns.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for TestScene {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// What the worker emitted, split by kind for assertions.
    #[derive(Default)]
    struct Observed {
        frames: Mutex<Vec<(u64, u64)>>,
        errors: Mutex<Vec<RenderError>>,
        business: Mutex<Vec<(String, JsonValue)>>,
    }

    struct Rig {
        observed: Arc<Observed>,
        updates: Arc<Mutex<Vec<u64>>>,
        setup_calls: Arc<AtomicUsize>,
        teardowns: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        handle: WgpuHandle,
    }

    fn fast_recovery() -> RecoveryOptions {
        RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        }
    }

    fn spawn_rig(
        recovery: RecoveryOptions,
        destroy_at_serial: Option<u64>,
        fail_setup_from: usize,
        fail_setup_count: usize,
    ) -> Rig {
        let observed = Arc::new(Observed::default());
        let updates = Arc::new(Mutex::new(Vec::new()));
        let setup_calls = Arc::new(AtomicUsize::new(0));
        let teardowns = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            recovery,
            ..Default::default()
        });
        let frame_sink: FrameSink = {
            let observed = observed.clone();
            Arc::new(move |frame| {
                observed
                    .frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((frame.serial(), frame.generation()));
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| match event {
                RenderEvent::Error(error) => observed
                    .errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(error),
                RenderEvent::Business { name, data } => observed
                    .business
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((name.to_string(), data)),
                _ => {}
            })
        };
        let scene = TestScene {
            updates: updates.clone(),
            setup_calls: setup_calls.clone(),
            teardowns: teardowns.clone(),
            dropped: dropped.clone(),
            destroy_at_serial,
            fail_setup_from,
            fail_setup_count,
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        handle.set_continuous(true);
        Rig {
            observed,
            updates,
            setup_calls,
            teardowns,
            dropped,
            handle,
        }
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    fn errors(rig: &Rig) -> Vec<RenderError> {
        rig.observed
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn business(rig: &Rig) -> Vec<(String, JsonValue)> {
        rig.observed
            .business
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn frames(rig: &Rig) -> Vec<(u64, u64)> {
        rig.observed
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn recovered(rig: &Rig) -> Vec<JsonValue> {
        business(rig)
            .into_iter()
            .filter(|(name, _)| name == "deviceRecovered")
            .map(|(_, data)| data)
            .collect()
    }

    #[test]
    fn recovers_after_device_loss_and_keeps_update_order() {
        let rig = spawn_rig(fast_recovery(), Some(2), 0, 0);
        for sequence in 1..=3_u64 {
            rig.handle.update(SceneUpdate::Command {
                name: "seq".into(),
                args: sequence.into(),
            });
        }
        wait_for("deviceRecovered", || !recovered(&rig).is_empty());
        // Updates sent across the restart keep their order.
        for sequence in 4..=6_u64 {
            rig.handle.update(SceneUpdate::Command {
                name: "seq".into(),
                args: sequence.into(),
            });
        }
        wait_for("the updates applied in order", || {
            *rig.updates.lock().unwrap_or_else(|e| e.into_inner()) == [1, 2, 3, 4, 5, 6]
        });
        // Frames flow again on a new generation, with serials still climbing.
        wait_for("frames of the new generation", || {
            frames(&rig).iter().any(|&(_, generation)| generation >= 2)
        });
        let frames = frames(&rig);
        assert!(frames.iter().any(|&(_, generation)| generation == 1));
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 <= pair[1].1),
            "serials increase and generations never go backwards: {frames:?}"
        );
        let errors = errors(&rig);
        assert!(
            errors
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
            "the loss is reported as an error: {errors:?}"
        );
        assert!(
            !errors
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_RECOVERY_EXHAUSTED")
        );
        // The scene survived: torn down and set up again, never dropped.
        assert!(rig.setup_calls.load(Ordering::SeqCst) >= 2);
        assert!(rig.teardowns.load(Ordering::SeqCst) >= 1);
        assert!(!rig.dropped.load(Ordering::SeqCst));
        let recovered = recovered(&rig);
        assert_eq!(recovered.len(), 1, "one recovery episode: {recovered:?}");
        assert_eq!(recovered[0]["cause"], "ERR_NSH_RENDER_DEVICE_LOST");
        rig.handle.shutdown();
        wait_for("worker shutdown", || rig.dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn recovers_after_a_failing_setup() {
        // The second setup call (the first recovery retry) fails once.
        let rig = spawn_rig(fast_recovery(), Some(1), 2, 1);
        wait_for("deviceRecovered", || !recovered(&rig).is_empty());
        let recovered = recovered(&rig);
        assert_eq!(recovered.len(), 1);
        // The first recovery attempt met the failing setup; the retry worked.
        assert_eq!(recovered[0]["attempts"], 2);
        wait_for("frames of the new generation", || {
            frames(&rig).iter().any(|&(_, generation)| generation >= 2)
        });
        // Only the causing failure is an event; the retried setup failure is
        // logged, so one recovery is one error, not a storm.
        let errors = errors(&rig);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code, "ERR_NSH_RENDER_DEVICE_LOST");
        rig.handle.shutdown();
        wait_for("worker shutdown", || rig.dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn gives_up_after_bounded_attempts() {
        let started = Instant::now();
        let rig = spawn_rig(fast_recovery(), Some(1), 2, usize::MAX);
        wait_for("the terminal error", || {
            errors(&rig)
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_RECOVERY_EXHAUSTED")
        });
        // Backoff paced the retries: 20 ms before attempt 2, 40 ms before 3.
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "the backoff spaced the attempts"
        );
        // Exactly the cause and the terminal give-up reach the app; every
        // failed attempt in between is only logged.
        let errors = errors(&rig);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert_eq!(errors[0].code, "ERR_NSH_RENDER_DEVICE_LOST");
        assert!(recovered(&rig).is_empty());
        // The terminal error stops the worker and drops the scene.
        wait_for("the worker to stop", || rig.dropped.load(Ordering::SeqCst));
        assert!(rig.setup_calls.load(Ordering::SeqCst) >= 3);
    }
}

#[cfg(test)]
mod clock_tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    /// A scene that draws nothing (the untouched target still presents);
    /// the worker's clock behavior is observed through the frame sink, the
    /// events and the emitted stats. Updates are counted: an applied update
    /// proves the worker has processed every message ordered before it.
    struct TestScene {
        updates: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl WgpuScene for TestScene {
        fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
            Ok(())
        }

        fn update(&mut self, _cx: &WgpuContext, _update: SceneUpdate) -> Result<(), RenderError> {
            self.updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn render(
            &mut self,
            _cx: &WgpuContext,
            _target: &mut WgpuTarget<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }
    }

    impl Drop for TestScene {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// What the worker emitted, split by kind for assertions.
    #[derive(Default)]
    struct Observed {
        frames: Mutex<Vec<(u64, u64)>>,
        stats: Mutex<Vec<RenderStats>>,
        errors: Mutex<Vec<RenderError>>,
        business: Mutex<Vec<(String, JsonValue)>>,
    }

    struct Rig {
        domain: WgpuDeviceDomain,
        observed: Arc<Observed>,
        updates: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn frames(&self) -> Vec<(u64, u64)> {
            self.observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        /// The latest stats snapshot, if the worker emitted one.
        fn stats(&self) -> Option<RenderStats> {
            self.observed
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .last()
                .copied()
        }

        fn errors(&self) -> Vec<RenderError> {
            self.observed
                .errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn recovered(&self) -> Vec<JsonValue> {
            self.observed
                .business
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(name, _)| name == "deviceRecovered")
                .map(|(_, data)| data.clone())
                .collect()
        }

        /// Sends one clock tick and waits until the worker took it: the
        /// next tick reaches a worker that already applied this one, so the
        /// per-tick assertions below never depend on how fast the machine
        /// is, and no tick is folded into an unprocessed one.
        fn tick(&self, now: f64) {
            let before = self.handle.progress();
            self.domain.tick(now, 1.0 / 120.0);
            wait_for("the worker to take the tick", || {
                self.handle.progress() > before
            });
        }

        fn shutdown(&self) {
            self.handle.shutdown();
            wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
        }
    }

    fn spawn_rig(options: WgpuOptions) -> Rig {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            recovery: RecoveryOptions {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
            },
            ..options
        });
        let observed = Arc::new(Observed::default());
        let updates = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let frame_sink: FrameSink = {
            let observed = observed.clone();
            Arc::new(move |frame| {
                observed
                    .frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((frame.serial(), frame.generation()));
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| match event {
                RenderEvent::Error(error) => observed
                    .errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(error),
                RenderEvent::Business { name, data } => observed
                    .business
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((name.to_string(), data)),
                RenderEvent::Stats(stats) => observed
                    .stats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(stats),
            })
        };
        let scene = TestScene {
            updates: updates.clone(),
            dropped: dropped.clone(),
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        Rig {
            domain,
            observed,
            updates,
            dropped,
            handle,
        }
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    /// Waits for a stats snapshot that saw at least `ticks` ticks.
    fn wait_stats(rig: &Rig, ticks: u64) -> RenderStats {
        wait_for(&format!("stats with {ticks} ticks"), || {
            rig.stats().is_some_and(|stats| stats.ticks >= ticks)
        });
        rig.stats().expect("stats observed above")
    }

    /// The tick the worker starts from: however the first (dirty) frame
    /// renders — a platform tick or the stall valve — later assertions are
    /// relative to the state once it is in.
    fn settled(rig: &Rig) -> RenderStats {
        wait_for("the first frame", || !rig.frames().is_empty());
        rig.stats().expect("a frame emits stats")
    }

    #[test]
    fn stats_report_the_presenter_and_the_pool() {
        let rig = spawn_rig(WgpuOptions::default());
        settled(&rig);
        // The first frame's submit-time snapshot counts its own slot in
        // flight; the later display-time one already freed it.
        let stats = rig
            .observed
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .find(|stats| stats.pool_in_flight > 0)
            .expect("the submit-time snapshot reports its slot in flight");
        // On Apple the Metal device presents IOSurfaces; anything else is
        // the CPU readback — never mistaken for zero-copy either way.
        #[cfg(target_vendor = "apple")]
        assert_eq!(stats.present_mode, PresentMode::IoSurface);
        #[cfg(not(target_vendor = "apple"))]
        assert_eq!(stats.present_mode, PresentMode::Readback);
        assert_eq!(stats.generation, 1);
        assert_eq!(stats.pool_slots, 3);
        assert!(stats.pool_in_flight > 0 && stats.pool_in_flight <= 3);
        rig.shutdown();
    }

    #[test]
    fn stats_carry_the_target_size_and_bytes() {
        let rig = spawn_rig(WgpuOptions::default());
        let stats = settled(&rig);
        assert_eq!(stats.target, PhysicalSize::new(64, 64));
        // BGRA8/RGBA8: four bytes per texel.
        assert_eq!(stats.target_bytes, 64 * 64 * 4);
        rig.shutdown();
    }

    #[test]
    fn stats_measure_update_encode_and_present() {
        use std::cell::Cell;

        let rig = spawn_rig(WgpuOptions::default());
        rig.handle.set_continuous(true);
        settled(&rig);
        // Drive the clock past one full diagnostic second: snapshots then
        // carry that window's timings, same semantics as `effective_rate`.
        let now = Cell::new(10.0);
        wait_for("a full diagnostic window of frames", || {
            rig.tick(now.get());
            now.set(now.get() + 1.0 / 120.0);
            rig.stats().is_some_and(|stats| {
                stats.encode_ms > 0.0 && stats.present_ms > 0.0 && stats.slot_cycle_ms > 0.0
            })
        });
        // The window that applies an update reports its drain time once it
        // closes; keep ticking until that second elapses.
        rig.handle.update(SceneUpdate::Command {
            name: "touch".into(),
            args: JsonValue::Null,
        });
        wait_for("the update's window to close", || {
            rig.tick(now.get());
            now.set(now.get() + 1.0 / 120.0);
            rig.stats().is_some_and(|stats| stats.update_ms > 0.0)
        });
        rig.shutdown();
    }

    #[test]
    fn on_demand_renders_only_dirty_ticks_and_once_per_tick() {
        let rig = spawn_rig(WgpuOptions::default());
        let settled = settled(&rig);
        // Ticks alone render nothing once the worker is clean.
        rig.tick(10.0);
        rig.tick(11.0);
        assert_eq!(
            rig.frames().len(),
            1,
            "clean on-demand ticks render nothing"
        );
        // An update marks the worker dirty; the following tick draws it.
        rig.handle.update(SceneUpdate::Command {
            name: "touch".into(),
            args: JsonValue::Null,
        });
        rig.tick(12.0);
        wait_for("the update's frame", || rig.frames().len() == 2);
        // Two updates collapse into one frame for the next tick, and a
        // further tick without an update renders nothing.
        rig.handle.update(SceneUpdate::Command {
            name: "a".into(),
            args: JsonValue::Null,
        });
        rig.handle.update(SceneUpdate::Command {
            name: "b".into(),
            args: JsonValue::Null,
        });
        rig.tick(13.0);
        wait_for("the coalesced frame", || rig.frames().len() == 3);
        rig.tick(14.0);
        thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.frames().len(), 3, "at most one frame per dirty tick");
        let stats = wait_stats(&rig, settled.ticks + 5);
        assert_eq!(stats.ticks, settled.ticks + 5);
        assert!(stats.rendered >= 3);
        rig.shutdown();
    }

    #[test]
    fn continuous_renders_every_tick_and_stops_when_disabled() {
        let rig = spawn_rig(WgpuOptions::default());
        let settled = settled(&rig);
        rig.handle.set_continuous(true);
        for k in 1..=4 {
            rig.tick(k as f64);
        }
        wait_for("four continuous frames", || {
            rig.stats()
                .is_some_and(|stats| stats.rendered >= settled.rendered + 4)
        });
        let rendered = rig.stats().expect("stats").rendered;
        // Turning continuous off marks the worker dirty once: at most one
        // more frame, then ticks pass without rendering.
        rig.handle.set_continuous(false);
        rig.tick(5.0);
        rig.tick(6.0);
        thread::sleep(Duration::from_millis(30));
        let after = rig.stats().expect("stats").rendered;
        assert!(
            after <= rendered + 1,
            "a disabled continuous worker stops: {rendered} then {after}"
        );
        rig.shutdown();
    }

    #[test]
    fn the_domain_cap_skips_ticks_sooner_than_it() {
        let rig = spawn_rig(WgpuOptions {
            frame_rate: Some(60),
            ..Default::default()
        });
        rig.handle.set_continuous(true);
        let settled = settled(&rig);
        // Ticks at 120 Hz under a 60 fps cap: every other one renders. The
        // timestamps start past the first frame's (valve-rendered) time.
        for k in 1..=13 {
            rig.tick(10.0 + f64::from(k) / 120.0);
        }
        let stats = wait_stats(&rig, settled.ticks + 13);
        assert_eq!(stats.rendered, settled.rendered + 7, "{stats:?}");
        assert!(stats.skipped_capped >= 4, "{stats:?}");
        rig.shutdown();
    }

    #[test]
    fn a_viewports_frame_rate_overrides_the_domain_fallback() {
        let rig = spawn_rig(WgpuOptions {
            frame_rate: Some(30),
            ..Default::default()
        });
        rig.handle.set_continuous(true);
        assert_eq!(rig.domain.max_frame_rate(), Some(30));
        let settled = settled(&rig);
        // The domain fallback (30) applies to an unconfigured viewport:
        // ticks at 120 Hz render every fourth. The timestamps start past
        // the first frame's (valve-rendered) time.
        for k in 1..=13 {
            rig.tick(10.0 + f64::from(k) / 120.0);
        }
        let stats = wait_stats(&rig, settled.ticks + 13);
        assert_eq!(stats.rendered, settled.rendered + 4, "{stats:?}");
        // The viewport's own cap (120) overrides the domain fallback.
        rig.handle.set_frame_rate(Some(120));
        assert_eq!(rig.domain.max_frame_rate(), Some(120));
        let settled = rig.stats().expect("stats");
        for k in 14..=19 {
            rig.tick(10.0 + f64::from(k) / 120.0);
        }
        let stats = wait_stats(&rig, settled.ticks + 6);
        assert_eq!(stats.rendered, settled.rendered + 6, "{stats:?}");
        // A stricter per-viewport cap replaces the looser fallback too.
        rig.handle.set_frame_rate(Some(60));
        let settled = wait_stats(&rig, settled.ticks + 6);
        for k in 20..=25 {
            rig.tick(10.0 + f64::from(k) / 120.0);
        }
        let stats = wait_stats(&rig, settled.ticks + 6);
        assert_eq!(stats.rendered, settled.rendered + 3, "{stats:?}");
        // Removing the prop returns to the domain fallback.
        rig.handle.set_frame_rate(None);
        assert_eq!(rig.domain.max_frame_rate(), Some(30));
        rig.shutdown();
    }

    #[test]
    fn invisible_and_zero_sized_viewports_render_nothing() {
        let rig = spawn_rig(WgpuOptions::default());
        rig.handle.set_continuous(true);
        let settled = settled(&rig);
        // An update is ordered after `Visible(false)` on the worker's
        // channel: once it is applied the worker is hidden — no ticks (the
        // domain gates them), no stall valve, no frames.
        rig.handle.set_visible(false);
        rig.handle.update(SceneUpdate::Command {
            name: "hidden".into(),
            args: JsonValue::Null,
        });
        wait_for("the hidden state applied", || {
            rig.updates.load(Ordering::SeqCst) == 1
        });
        let frozen = rig.frames().len();
        rig.domain.tick(100.0, 1.0 / 120.0);
        rig.domain.tick(101.0, 1.0 / 120.0);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(rig.frames().len(), frozen, "hidden: no new frames");
        // Showing again marks the worker dirty: the first tick renders.
        rig.handle.set_visible(true);
        rig.tick(102.0);
        wait_for("the first frame after showing again", || {
            rig.frames().len() == frozen + 1
        });
        let stats = wait_stats(&rig, settled.ticks + 1);
        assert_eq!(
            stats.ticks,
            settled.ticks + 1,
            "the hidden phase's ticks never arrived: {stats:?}"
        );
        // A zero-sized viewport receives ticks but renders nothing. The
        // skips emit no stats themselves; they surface in the snapshot the
        // next render emits.
        rig.handle.resize(PhysicalSize::new(0, 0));
        rig.tick(103.0);
        rig.tick(104.0);
        thread::sleep(Duration::from_millis(30));
        assert_eq!(rig.frames().len(), frozen + 1, "zero-sized: no frames");
        rig.handle.resize(PhysicalSize::new(64, 64));
        rig.tick(105.0);
        wait_for("rendering resumes at a real size", || {
            rig.frames().len() == frozen + 2
        });
        let stats = wait_stats(&rig, stats.ticks + 3);
        assert!(
            stats.skipped_invisible >= 2,
            "zero-sized ticks are counted: {stats:?}"
        );
        rig.shutdown();
    }

    #[test]
    fn several_links_callbacks_in_one_vsync_fan_out_once_with_one_timestamp() {
        // Two viewports (workers) on one shared device domain.
        let first = spawn_rig(WgpuOptions::default());
        let domain = first.domain.clone();
        let second = spawn_rig_on(&domain);
        let settled_first = settled(&first);
        let settled_second = settled(&second);
        // Two display links reporting the same vsync (one timestamp) are
        // one tick; a stale callback (an older timestamp) is dropped too.
        domain.tick(42.0, 1.0 / 60.0);
        domain.tick(42.0, 1.0 / 60.0);
        domain.tick(41.0, 1.0 / 60.0);
        // Both were clean: nothing renders, so count via a dirty frame each.
        first.handle.update(SceneUpdate::Command {
            name: "a".into(),
            args: JsonValue::Null,
        });
        second.handle.update(SceneUpdate::Command {
            name: "b".into(),
            args: JsonValue::Null,
        });
        domain.tick(43.0, 1.0 / 60.0);
        domain.tick(43.0, 1.0 / 60.0);
        wait_for("both viewports' frames", || {
            first.frames().len() >= 2 && second.frames().len() >= 2
        });
        let first_stats = wait_stats(&first, settled_first.ticks + 2);
        let second_stats = wait_stats(&second, settled_second.ticks + 2);
        assert_eq!(
            first_stats.ticks,
            settled_first.ticks + 2,
            "{first_stats:?}"
        );
        assert_eq!(
            second_stats.ticks,
            settled_second.ticks + 2,
            "{second_stats:?}"
        );
        assert_eq!(first_stats.tick_timestamp, 43.0);
        assert_eq!(second_stats.tick_timestamp, 43.0);
        assert_eq!(first_stats.tick_interval, second_stats.tick_interval);
        first.shutdown();
        second.shutdown();
    }

    /// `spawn_rig` on an existing domain, for multi-viewport tests.
    fn spawn_rig_on(domain: &WgpuDeviceDomain) -> Rig {
        let observed = Arc::new(Observed::default());
        let updates = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let frame_sink: FrameSink = {
            let observed = observed.clone();
            Arc::new(move |frame| {
                observed
                    .frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((frame.serial(), frame.generation()));
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| match event {
                RenderEvent::Error(error) => observed
                    .errors
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(error),
                RenderEvent::Business { name, data } => observed
                    .business
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((name.to_string(), data)),
                RenderEvent::Stats(stats) => observed
                    .stats
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(stats),
            })
        };
        let scene = TestScene {
            updates: updates.clone(),
            dropped: dropped.clone(),
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        Rig {
            domain: domain.clone(),
            observed,
            updates,
            dropped,
            handle,
        }
    }

    #[test]
    fn wake_reaches_an_invisible_worker_and_recovers_it() {
        let rig = spawn_rig(WgpuOptions::default());
        rig.handle.set_continuous(true);
        settled(&rig);
        // Ordered after `Visible(false)`: once the update is applied the
        // worker is hidden, so no frames can arrive from here on.
        rig.handle.set_visible(false);
        rig.handle.update(SceneUpdate::Command {
            name: "hidden".into(),
            args: JsonValue::Null,
        });
        wait_for("the hidden state applied", || {
            rig.updates.load(Ordering::SeqCst) == 1
        });
        let frozen = rig.frames().len();
        assert!(rig.domain.force_device_lost());
        // The hidden worker wakes, notices the loss and recovers: the cause
        // is one error event, then deviceRecovered — and still no frames.
        wait_for("the loss reported", || {
            rig.errors()
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST")
        });
        wait_for("recovery while hidden", || !rig.recovered().is_empty());
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            rig.frames().len(),
            frozen,
            "a hidden viewport renders nothing"
        );
        // Showing again draws on the new generation at the first tick.
        rig.handle.set_visible(true);
        rig.tick(200.0);
        wait_for("a frame of the new generation", || {
            rig.frames().iter().any(|&(_, generation)| generation == 2)
        });
        rig.shutdown();
    }

    #[test]
    fn the_stall_valve_renders_a_dirty_worker_without_ticks() {
        let rig = spawn_rig(WgpuOptions::default());
        // No clock at all: the first (dirty) frame still renders, after
        // about the stall deadline.
        wait_for("the first frame without any tick", || {
            !rig.frames().is_empty()
        });
        // A clean on-demand worker then sleeps: no valve, no frames.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(rig.frames().len(), 1, "a clean worker stays asleep");
        // A new update re-arms the valve: rendered without a tick.
        rig.handle.update(SceneUpdate::Command {
            name: "touch".into(),
            args: JsonValue::Null,
        });
        wait_for("the valve's frame", || rig.frames().len() == 2);
        rig.shutdown();
    }
}

#[cfg(test)]
mod readback_tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::readback::{ERR_READBACK_OUT_OF_BOUNDS, ERR_READBACK_TOO_LARGE};
    use super::*;

    /// What the worker emitted, split by kind for assertions.
    #[derive(Default)]
    struct Observed {
        results: Mutex<Vec<ReadbackResult>>,
        errors: Mutex<Vec<RenderError>>,
        frames: Mutex<Vec<(u64, u64)>>,
        setup_calls: AtomicUsize,
        dropped: AtomicBool,
    }

    /// What the scene records on its first frame of each generation.
    struct Plan {
        /// The R32Uint texture's extent; setup writes each texel's
        /// `y * width + x` id with `queue.write_texture`.
        texture_size: (u32, u32),
        /// Requests issued on the first frame of every generation.
        requests: Vec<(u64, [u32; 2], PhysicalSize)>,
        /// Destroy the device at this frame serial (a real restart).
        destroy_at_serial: Option<u64>,
    }

    /// A scene with a known id texture that issues its plan's readback
    /// requests on the first frame of every generation and collects the
    /// delivered results.
    struct TestScene {
        plan: Plan,
        observed: Arc<Observed>,
        texture: Option<wgpu::Texture>,
        /// The generations whose first frame already issued its requests.
        requested: Vec<u64>,
    }

    impl WgpuScene for TestScene {
        fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
            self.observed.setup_calls.fetch_add(1, Ordering::SeqCst);
            let (width, height) = self.plan.texture_size;
            let texture = cx.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("readback test ids"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R32Uint,
                usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            let texels: Vec<u32> = (0..width * height).collect();
            let bytes: Vec<u8> = texels
                .iter()
                .flat_map(|texel| texel.to_le_bytes())
                .collect();
            cx.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(width * 4),
                    rows_per_image: Some(height),
                },
                wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
            );
            self.texture = Some(texture);
            Ok(())
        }

        fn render(
            &mut self,
            cx: &WgpuContext,
            target: &mut WgpuTarget<'_>,
        ) -> Result<(), RenderError> {
            if !self.requested.contains(&cx.generation) {
                self.requested.push(cx.generation);
                let texture = self.texture.as_ref().expect("setup created the texture");
                for &(request, origin, size) in &self.plan.requests {
                    target.readback(
                        texture,
                        ReadbackRequest {
                            request,
                            origin,
                            size,
                        },
                    );
                }
            }
            if self.plan.destroy_at_serial == Some(target.serial) {
                cx.device.destroy();
            }
            Ok(())
        }

        fn readback(&mut self, _cx: &WgpuContext, result: ReadbackResult) {
            self.observed
                .results
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(result);
        }

        fn teardown(&mut self) {
            self.texture = None;
        }
    }

    impl Drop for TestScene {
        fn drop(&mut self) {
            self.observed.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct Rig {
        observed: Arc<Observed>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn results(&self) -> Vec<ReadbackResult> {
            self.observed
                .results
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn errors(&self) -> Vec<RenderError> {
            self.observed
                .errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn frames(&self) -> Vec<(u64, u64)> {
            self.observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn shutdown(&self) {
            self.handle.shutdown();
            wait_for("worker shutdown", || {
                self.observed.dropped.load(Ordering::SeqCst)
            });
        }
    }

    fn spawn_rig(plan: Plan) -> Rig {
        let observed = Arc::new(Observed::default());
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            recovery: RecoveryOptions {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
            },
            ..Default::default()
        });
        let frame_sink: FrameSink = {
            let observed = observed.clone();
            Arc::new(move |frame| {
                observed
                    .frames
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((frame.serial(), frame.generation()));
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| {
                if let RenderEvent::Error(error) = event {
                    observed
                        .errors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(error);
                }
            })
        };
        let scene = TestScene {
            plan,
            observed: observed.clone(),
            texture: None,
            requested: Vec::new(),
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        handle.set_continuous(true);
        Rig { observed, handle }
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    /// The id pattern's texel value: `y * width + x` little-endian.
    fn texel(x: u32, y: u32, width: u32) -> [u8; 4] {
        (y * width + x).to_le_bytes()
    }

    #[test]
    fn readback_returns_exactly_the_requested_texel() {
        let rig = spawn_rig(Plan {
            texture_size: (4, 4),
            requests: vec![(42, [2, 1], PhysicalSize::new(1, 1))],
            destroy_at_serial: None,
        });
        wait_for("the readback result", || !rig.results().is_empty());
        let results = rig.results();
        assert_eq!(results.len(), 1, "{results:?}");
        let result = &results[0];
        assert_eq!(result.request, 42);
        assert_eq!(result.generation, 1);
        assert_eq!(result.serial, 1);
        assert_eq!(result.origin, [2, 1]);
        assert_eq!(result.size, PhysicalSize::new(1, 1));
        assert_eq!(result.bytes_per_texel, 4);
        // The 1×1 texel is exactly its four bytes: the 256-byte row
        // alignment of the staging buffer never leaks into the result.
        assert_eq!(result.bytes.len(), 4);
        assert_eq!(result.bytes, texel(2, 1, 4));
        rig.shutdown();
    }

    #[test]
    fn readback_rows_are_tightly_packed() {
        let rig = spawn_rig(Plan {
            texture_size: (4, 4),
            requests: vec![(7, [1, 1], PhysicalSize::new(3, 2))],
            destroy_at_serial: None,
        });
        wait_for("the readback result", || !rig.results().is_empty());
        let results = rig.results();
        assert_eq!(results.len(), 1, "{results:?}");
        let result = &results[0];
        assert_eq!(result.request, 7);
        assert_eq!(result.bytes_per_texel, 4);
        // Two rows of three texels each, tightly packed top to bottom.
        assert_eq!(result.bytes.len(), 24);
        let (rows, rest) = result.bytes.as_chunks::<4>();
        assert!(rest.is_empty());
        assert_eq!(
            rows,
            [
                texel(1, 1, 4),
                texel(2, 1, 4),
                texel(3, 1, 4),
                texel(1, 2, 4),
                texel(2, 2, 4),
                texel(3, 2, 4),
            ]
        );
        rig.shutdown();
    }

    #[test]
    fn invalid_readback_requests_are_errors_not_renders() {
        let rig = spawn_rig(Plan {
            texture_size: (256, 256),
            requests: vec![
                // 128×129×4 = 66 048 bytes, over the 64 KiB limit, in bounds.
                (1, [0, 0], PhysicalSize::new(128, 129)),
                // Reaches one texel past the 256×256 texture.
                (2, [255, 255], PhysicalSize::new(2, 2)),
                // An empty extent.
                (3, [0, 0], PhysicalSize::new(0, 1)),
            ],
            destroy_at_serial: None,
        });
        wait_for("the three readback errors", || rig.errors().len() >= 3);
        let codes: Vec<&str> = rig.errors().iter().map(|error| error.code).collect();
        for expected in [
            ERR_READBACK_TOO_LARGE,
            ERR_READBACK_OUT_OF_BOUNDS,
            "ERR_NSH_RENDER_INVALID_OPERATION",
        ] {
            assert!(codes.contains(&expected), "missing {expected}: {codes:?}");
        }
        // Rejected requests never reach the GPU: no result, no restart,
        // and the worker keeps rendering frames on the same generation.
        assert!(rig.results().is_empty(), "{:?}", rig.results());
        assert_eq!(rig.observed.setup_calls.load(Ordering::SeqCst), 1);
        let rendered = rig.frames().len();
        wait_for("frames after the rejected requests", || {
            rig.frames().len() >= rendered + 2
        });
        assert_eq!(rig.observed.setup_calls.load(Ordering::SeqCst), 1);
        assert!(
            !rig.errors()
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
            "a rejected request must not restart the device: {:?}",
            rig.errors()
        );
        rig.shutdown();
    }

    #[test]
    fn readbacks_do_not_survive_a_device_restart() {
        // Frame 1 of generation 1 records the request and then destroys
        // the device; the restart re-issues the request on generation 2.
        let rig = spawn_rig(Plan {
            texture_size: (4, 4),
            requests: vec![(1, [0, 0], PhysicalSize::new(1, 1))],
            destroy_at_serial: Some(1),
        });
        wait_for("the restart", || {
            rig.observed.setup_calls.load(Ordering::SeqCst) >= 2
        });
        wait_for("the generation-2 result", || {
            rig.results().iter().any(|result| result.generation == 2)
        });
        let delivered: Vec<(u64, u64, u64)> = rig
            .results()
            .iter()
            .map(|result| (result.request, result.generation, result.serial))
            .collect();
        assert!(
            delivered.iter().all(|&(_, generation, _)| generation >= 2),
            "no result of the dead generation is delivered: {delivered:?}"
        );
        assert!(
            rig.errors()
                .iter()
                .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
            "the restart was exercised: {:?}",
            rig.errors()
        );
        rig.shutdown();
    }
}

#[cfg(test)]
mod target_tests {
    use std::{
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
        },
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    /// A scene that renders nothing; the worker's `targetChanged` report is
    /// observed through the business events, frames through the frame sink.
    struct TestScene {
        dropped: Arc<AtomicBool>,
    }

    impl WgpuScene for TestScene {
        fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
            Ok(())
        }

        fn render(
            &mut self,
            _cx: &WgpuContext,
            _target: &mut WgpuTarget<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }
    }

    impl Drop for TestScene {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    /// What the worker emitted, split by kind for assertions.
    #[derive(Default)]
    struct Observed {
        business: Mutex<Vec<(String, JsonValue)>>,
        frames: AtomicU64,
    }

    struct Rig {
        observed: Arc<Observed>,
        dropped: Arc<AtomicBool>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn target_changed(&self) -> Vec<JsonValue> {
            self.observed
                .business
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .filter(|(name, _)| name == "targetChanged")
                .map(|(_, data)| data.clone())
                .collect()
        }

        fn frames(&self) -> u64 {
            self.observed.frames.load(Ordering::SeqCst)
        }

        fn shutdown(&self) {
            self.handle.shutdown();
            wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
        }
    }

    fn spawn_rig(preference: TargetPreference) -> Rig {
        let observed = Arc::new(Observed::default());
        let dropped = Arc::new(AtomicBool::new(false));
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            target: preference,
            recovery: RecoveryOptions {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
            },
            ..Default::default()
        });
        let frame_sink: FrameSink = {
            let observed = observed.clone();
            Arc::new(move |_| {
                observed.frames.fetch_add(1, Ordering::SeqCst);
            })
        };
        let event_sink: EventSink = {
            let observed = observed.clone();
            Arc::new(move |event| {
                if let RenderEvent::Business { name, data } = event {
                    observed
                        .business
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name.to_string(), data));
                }
            })
        };
        let scene = TestScene {
            dropped: dropped.clone(),
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        handle.set_continuous(true);
        Rig {
            observed,
            dropped,
            handle,
        }
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    #[test]
    fn target_downgrades_are_reported_once_as_target_changed() {
        let rig = spawn_rig(TargetPreference {
            sample_count: 4,
            ..Default::default()
        });
        wait_for("the targetChanged report", || {
            !rig.target_changed().is_empty()
        });
        let events = rig.target_changed();
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert_eq!(event["requested"]["sampleCount"], 4);
        assert_eq!(event["requested"]["colorSpace"], "srgb");
        assert_eq!(event["requested"]["alpha"], "opaque");
        assert_eq!(event["granted"]["sampleCount"], 1);
        assert_eq!(event["granted"]["colorSpace"], "srgb");
        assert_eq!(event["granted"]["alpha"], "opaque");
        assert_eq!(event["granted"]["copySource"], true);
        assert_eq!(
            event["granted"]["format"],
            JsonValue::from(format!("{:?}", target::platform_format()))
        );
        assert_eq!(event["reasons"], json!(["msaa-not-implemented"]));
        // Frames keep flowing; the report is not repeated.
        let frames = rig.frames();
        wait_for("more frames", || rig.frames() >= frames + 3);
        assert_eq!(
            rig.target_changed().len(),
            1,
            "still exactly one report: {:?}",
            rig.target_changed()
        );
        rig.shutdown();
    }

    #[test]
    fn a_fully_granted_preference_reports_no_target_changed() {
        let rig = spawn_rig(TargetPreference::default());
        // Render a few frames: no downgrade exists, so nothing is reported.
        wait_for("the first frames", || rig.frames() >= 3);
        assert!(
            rig.target_changed().is_empty(),
            "{:?}",
            rig.target_changed()
        );
        rig.shutdown();
    }
}

#[cfg(test)]
mod backpressure_tests {
    use std::{
        sync::{Condvar, Mutex, atomic::AtomicUsize},
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    /// A scene that renders nothing and records the updates it applied and
    /// how often `reset` ran. Its `setup` waits on a gate so the test
    /// decides when the worker's first generation may exist, and can fail
    /// its first calls to keep the worker generation-less during a recovery
    /// backoff.
    struct TestScene {
        updates: Arc<Mutex<Vec<u64>>>,
        resets: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        fail_setups: usize,
        setup_calls: usize,
    }

    impl WgpuScene for TestScene {
        fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
            let (open, released) = &*self.gate;
            let mut open = open.lock().unwrap_or_else(|e| e.into_inner());
            while !*open {
                open = released.wait(open).unwrap_or_else(|e| e.into_inner());
            }
            drop(open);
            self.setup_calls += 1;
            if self.setup_calls <= self.fail_setups {
                return Err(RenderError::invalid("forced setup failure"));
            }
            Ok(())
        }

        fn update(&mut self, _cx: &WgpuContext, update: SceneUpdate) -> Result<(), RenderError> {
            if let SceneUpdate::Command { args, .. } = update {
                self.updates
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(args.as_u64().expect("a sequence number"));
            }
            Ok(())
        }

        fn render(
            &mut self,
            _cx: &WgpuContext,
            _target: &mut WgpuTarget<'_>,
        ) -> Result<(), RenderError> {
            Ok(())
        }

        fn reset(&mut self, _cx: &WgpuContext) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl Drop for TestScene {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct Rig {
        updates: Arc<Mutex<Vec<u64>>>,
        resets: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
        frames: Arc<AtomicU64>,
        gate: Arc<(Mutex<bool>, Condvar)>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn updates(&self) -> Vec<u64> {
            self.updates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        }

        fn frames(&self) -> u64 {
            self.frames.load(Ordering::SeqCst)
        }

        /// Lets the scene's `setup` proceed.
        fn open_setup_gate(&self) {
            let (open, released) = &*self.gate;
            *open.lock().unwrap_or_else(|e| e.into_inner()) = true;
            released.notify_all();
        }

        fn update(&self, sequence: u64) {
            self.handle.update(SceneUpdate::Command {
                name: "seq".into(),
                args: sequence.into(),
            });
        }

        fn shutdown(&self) {
            self.handle.shutdown();
            wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
        }
    }

    /// Spawns a worker whose scene blocks in `setup` until
    /// `Rig::open_setup_gate`: messages sent before that are processed in
    /// order once the worker moves on. `fail_setups` setup calls fail after
    /// the gate opens, driving a real recovery backoff.
    fn spawn_rig(fail_setups: usize) -> Rig {
        let updates = Arc::new(Mutex::new(Vec::new()));
        let resets = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let frames = Arc::new(AtomicU64::new(0));
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            recovery: RecoveryOptions {
                max_attempts: 3,
                initial_backoff: Duration::from_millis(20),
                max_backoff: Duration::from_millis(40),
            },
            ..Default::default()
        });
        let frame_sink: FrameSink = {
            let frames = frames.clone();
            Arc::new(move |_| {
                frames.fetch_add(1, Ordering::SeqCst);
            })
        };
        let event_sink: EventSink = Arc::new(|_| {});
        let scene = TestScene {
            updates: updates.clone(),
            resets: resets.clone(),
            dropped: dropped.clone(),
            gate: gate.clone(),
            fail_setups,
            setup_calls: 0,
        };
        let handle = domain.spawn(scene, frame_sink, event_sink);
        handle.resize(PhysicalSize::new(64, 64));
        handle.set_continuous(true);
        Rig {
            updates,
            resets,
            dropped,
            frames,
            gate,
            handle,
        }
    }

    fn wait_for(what: &str, condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            if condition() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(condition(), "timed out waiting for {what}");
    }

    #[test]
    fn overload_reports_one_error_per_episode() {
        let latch = OverloadLatch::default();
        assert_eq!(latch.note_drop(), 1, "the first drop is reported");
        assert_eq!(latch.note_drop(), 2, "later drops only count");
        // A single delivery is not a recovery: a channel that flaps at its
        // bound would otherwise report an episode per gap.
        for delivered in 1..RECOVERY_DELIVERIES {
            assert_eq!(latch.note_delivery(), None, "delivery {delivered}");
        }
        assert_eq!(latch.note_delivery(), Some(2), "the sustained recovery");
        assert_eq!(latch.note_delivery(), None, "the episode ended");
        // A drop after the recovery is a new episode: reported again.
        assert_eq!(latch.note_drop(), 1);
        // A reset forgets the episode without reporting it.
        latch.clear();
        assert_eq!(latch.note_delivery(), None);
        assert_eq!(latch.note_drop(), 1, "a forgotten episode restarts");
    }

    #[test]
    fn reset_drops_pending_updates_and_calls_the_scene() {
        let rig = spawn_rig(0);
        // Sent while the worker is still in its first `setup`: update 1 is
        // queued when the reset runs, so the reset drops it and the scene
        // never applies it.
        rig.update(1);
        rig.handle.reset();
        rig.update(2);
        rig.open_setup_gate();
        wait_for("the updates surviving the reset", || rig.updates() == [2]);
        // The reset is ordered before update 2: it already ran.
        assert_eq!(rig.resets.load(Ordering::SeqCst), 1);
        // Updates sent after the reset still reach the scene...
        rig.update(3);
        wait_for("the post-reset update", || rig.updates() == [2, 3]);
        // ... and the worker keeps rendering frames.
        let frames = rig.frames();
        wait_for("frames after the reset", || rig.frames() >= frames + 2);
        rig.shutdown();
    }

    #[test]
    fn reset_before_a_generation_still_clears_the_queue() {
        // The first two setup calls fail: the worker spends a recovery
        // backoff with no generation at all, and the reset is processed
        // there — the queue clears, the scene's reset cannot run, and
        // nothing panics.
        let rig = spawn_rig(2);
        rig.update(1);
        rig.handle.reset();
        rig.update(2);
        rig.open_setup_gate();
        wait_for("the updates surviving the reset", || rig.updates() == [2]);
        assert_eq!(rig.resets.load(Ordering::SeqCst), 0);
        // Recovery then establishes a generation and rendering continues.
        wait_for("frames after the recovery", || rig.frames() > 0);
        rig.shutdown();
    }
}
