//! Asynchronous wgpu scene workers and native/readback frame delivery.
//!
//! Device creation, updates, command recording, submission and readback happen
//! off the platform UI thread. On Apple platforms a Metal device renders into
//! IOSurfaces; no pixels are read back on that path. Other devices use RGBA8
//! readback frames.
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
//! `ERR_NSH_RENDER_RECOVERY_EXHAUSTED` error and stops the worker.

use std::{
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError};
use nsh_render::{PhysicalSize, RenderError, RenderFrame, RenderStats, SceneUpdate, UpdateQueue};
use serde_json::{Value as JsonValue, json};

mod domain;
#[cfg(target_vendor = "apple")]
mod surface;

pub use domain::{RecoveryOptions, WgpuContext, WgpuDeviceDomain, WgpuOptions};
#[cfg(target_vendor = "apple")]
pub use objc2_io_surface::IOSurfaceRef;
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
}

impl WgpuFrame {
    /// The frame serial regardless of its presentation representation.
    pub fn serial(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.serial,
            #[cfg(target_vendor = "apple")]
            Self::Surface { serial, .. } => *serial,
        }
    }

    /// The device generation that produced the frame.
    pub fn generation(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.generation,
            #[cfg(target_vendor = "apple")]
            Self::Surface { generation, .. } => *generation,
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
    /// Counters after a submitted or displayed frame.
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

    /// Releases the resources of the current device generation.
    ///
    /// Called before every `setup` — including the first and every recovery
    /// retry — so it must be safe after a failed `setup` and safe to repeat.
    /// The scene object itself survives: keep its CPU state.
    fn teardown(&mut self) {}
}

/// A running scene. Methods are cheap, non-blocking channel operations.
#[derive(Clone)]
pub struct WgpuHandle {
    tx: Sender<Message>,
    event_sink: EventSink,
}

impl WgpuHandle {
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

    /// Requests worker shutdown without joining it on the caller's thread.
    pub fn shutdown(&self) {
        let _ = self.tx.try_send(Message::Shutdown);
    }

    fn send(&self, message: Message) {
        if let Err(TrySendError::Full(_)) = self.tx.try_send(message) {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                "ERR_NSH_QUOTA_EXCEEDED",
                "the render worker channel is full",
            )));
        }
    }
}

pub(crate) fn spawn<S: WgpuScene>(
    domain: WgpuDeviceDomain,
    scene: S,
    frame_sink: FrameSink,
    event_sink: EventSink,
) -> WgpuHandle {
    let (tx, rx) = crossbeam_channel::bounded(domain.options().update_capacity.max(1));
    let worker_events = event_sink.clone();
    thread::Builder::new()
        .name(format!("nsh-render-wgpu-{}", domain.id()))
        .spawn(move || Worker::new(scene, domain, rx, frame_sink, worker_events).run())
        .expect("create the wgpu render worker");
    WgpuHandle { tx, event_sink }
}

#[derive(Debug)]
enum Message {
    Update(SceneUpdate),
    Resize(PhysicalSize),
    Continuous(bool),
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

enum TargetBacking {
    Readback {
        buffer: wgpu::Buffer,
        padded_bytes_per_row: u32,
    },
    #[cfg(target_vendor = "apple")]
    Surface {
        surface: objc2_core_foundation::CFRetained<IOSurfaceRef>,
    },
}

struct TargetSlot {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    size: PhysicalSize,
    in_flight: bool,
    backing: TargetBacking,
}

/// One frame completion of the current generation: slot index, frame serial
/// and the map/submission result.
type Completion = (usize, u64, Result<(), String>);

/// Everything derived from one device generation: the context, the target
/// pool, the presentation state and the completion channel. A restart drops
/// all of it; late completion callbacks of the old generation then fail to
/// send on their dropped channel, so no stale frame can be delivered.
struct Generation {
    cx: WgpuContext,
    slots: Vec<TargetSlot>,
    shown: Option<usize>,
    established: Instant,
    completed_tx: Sender<Completion>,
    completed: Receiver<Completion>,
}

fn readback_targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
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
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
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
            }
        })
        .collect()
}

fn targets(
    device: &wgpu::Device,
    size: PhysicalSize,
    format: wgpu::TextureFormat,
) -> Vec<TargetSlot> {
    #[cfg(target_vendor = "apple")]
    if format == wgpu::TextureFormat::Bgra8Unorm
        && let Some(slots) = surface::slots(device, size)
    {
        log::info!("render target presentation: IOSurface (BGRA8Unorm)");
        return slots;
    }
    log::info!("render target presentation: asynchronous CPU readback ({format:?})");
    readback_targets(device, size, format)
}

/// One scene's render worker: owns the scene, the pending updates and the
/// current device generation, and drives recovery after a failure.
struct Worker<S> {
    scene: S,
    domain: WgpuDeviceDomain,
    rx: Receiver<Message>,
    frame_sink: FrameSink,
    event_sink: EventSink,
    options: WgpuOptions,
    diagnostics: Diagnostics,
    generation: Option<Generation>,
    /// The generation of the last acquired device (0 before the first).
    previous_generation: u64,
    /// Restarts since the last generation that reached `stable_for`.
    restart_streak: u32,
    updates: UpdateQueue,
    size: PhysicalSize,
    continuous: bool,
    dirty: bool,
    serial: u64,
    stats: RenderStats,
    running: bool,
}

impl<S: WgpuScene> Worker<S> {
    fn new(
        scene: S,
        domain: WgpuDeviceDomain,
        rx: Receiver<Message>,
        frame_sink: FrameSink,
        event_sink: EventSink,
    ) -> Self {
        let options = domain.options().clone();
        let updates = UpdateQueue::new(options.update_capacity.max(1));
        Self {
            scene,
            domain,
            rx,
            frame_sink,
            event_sink,
            options,
            diagnostics: Diagnostics::from_env(),
            generation: None,
            previous_generation: 0,
            restart_streak: 0,
            updates,
            size: PhysicalSize::new(1, 1),
            continuous: false,
            dirty: true,
            serial: 0,
            stats: RenderStats::default(),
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
        self.diagnostics.setup_calls += 1;
        if self.diagnostics.force_setup_failure_at == Some(self.diagnostics.setup_calls) {
            return Err(RenderError::new(
                "ERR_NSH_RENDER_FORCED_FAILURE",
                "setup forced to fail by NSH_RENDER_FORCE_SETUP_FAILURE",
            ));
        }
        self.scene.setup(&cx)?;
        self.previous_generation = cx.generation;
        let slots = targets(&cx.device, self.size, cx.target_format());
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        self.generation = Some(Generation {
            cx,
            slots,
            shown: None,
            established: Instant::now(),
            completed_tx,
            completed,
        });
        self.dirty = true;
        Ok(())
    }

    /// One turn of the worker loop: finish completed frames, notice a lost or
    /// replaced device, pump messages, apply updates and render one frame.
    fn iterate(&mut self) {
        if let Some(cause) = self.collect_completed() {
            self.restart(cause);
            return;
        }
        if let Some(cause) = self.restart_cause() {
            self.restart(cause);
            return;
        }
        let in_flight = self
            .generation
            .as_ref()
            .is_some_and(|generation| generation.slots.iter().any(|slot| slot.in_flight));
        let message = if self.continuous {
            self.rx.recv_timeout(Duration::from_millis(16))
        } else if in_flight {
            self.rx.recv_timeout(Duration::from_millis(4))
        } else {
            self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        match message {
            Ok(message) => self.apply_message(message),
            Err(RecvTimeoutError::Timeout) => {}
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
            for update in self.updates.drain() {
                if let Err(error) = self.scene.update(&generation.cx, update) {
                    (self.event_sink)(RenderEvent::Error(error));
                }
            }
        }
        if let Some(cause) = self.render() {
            self.restart(cause);
            return;
        }
        // wgpu fires the device-lost callback from `poll`; polling every turn
        // keeps loss detection off the blocking path.
        if let Some(generation) = self.generation.as_ref() {
            let _ = generation.cx.device.poll(wgpu::PollType::Poll);
        }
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
        // channel: in-flight callbacks of the dead device go nowhere.
        self.generation = None;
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
                if let Err(error) = self.updates.push(update) {
                    (self.event_sink)(RenderEvent::Error(error));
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
            Message::Shutdown => self.running = false,
        }
    }

    /// Delivers completed frames of the current generation and returns the
    /// restart cause when a frame completion failed.
    fn collect_completed(&mut self) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        let mut cause = None;
        while let Ok((index, serial, result)) = generation.completed.try_recv() {
            let Some(slot) = generation.slots.get_mut(index) else {
                continue;
            };
            slot.in_flight = false;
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
                        self.stats.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(self.stats));
                    }
                    #[cfg(target_vendor = "apple")]
                    TargetBacking::Surface { surface } => {
                        (self.frame_sink)(WgpuFrame::Surface {
                            surface: SharedIOSurface(surface.clone()),
                            size: slot.size,
                            serial,
                            generation: generation.cx.generation,
                        });
                        generation.shown = Some(index);
                        self.stats.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(self.stats));
                    }
                },
                Err(error) => {
                    if let TargetBacking::Readback { buffer, .. } = &slot.backing {
                        buffer.unmap();
                    }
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

    /// Renders and submits one frame, and returns the restart cause when the
    /// scene's `render` failed.
    fn render(&mut self) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        if self.size.width > self.options.max_side || self.size.height > self.options.max_side {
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
            generation.slots = targets(
                &generation.cx.device,
                self.size,
                generation.cx.target_format(),
            );
            generation.shown = None;
            self.dirty = true;
        }

        if !(self.dirty || self.continuous) || self.size.is_empty() {
            return None;
        }
        let free = generation
            .slots
            .iter()
            .enumerate()
            .position(|(index, slot)| {
                if slot.in_flight {
                    return false;
                }
                match &slot.backing {
                    TargetBacking::Readback { .. } => true,
                    #[cfg(target_vendor = "apple")]
                    TargetBacking::Surface { surface } => {
                        generation.shown != Some(index) && !surface.is_in_use()
                    }
                }
            });
        let Some(index) = free else {
            self.stats.dropped += 1;
            self.dirty = true;
            return None;
        };
        let slot = &mut generation.slots[index];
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
        };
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
        generation.cx.queue.submit([encoder.finish()]);
        slot.in_flight = true;
        self.stats.submitted += 1;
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
                        let _ =
                            mapped.send((index, serial, result.map_err(|error| error.to_string())));
                    });
            }
            #[cfg(target_vendor = "apple")]
            TargetBacking::Surface { .. } => {
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, serial, Ok(())));
                });
            }
        }
        (self.event_sink)(RenderEvent::Stats(self.stats));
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
        let slots = targets(&cx.device, PhysicalSize::new(64, 32), cx.target_format());
        assert_eq!(slots.len(), 3);
        assert!(slots.iter().all(|slot| {
            matches!(slot.backing, TargetBacking::Surface { .. }) && !slot.in_flight
        }));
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
