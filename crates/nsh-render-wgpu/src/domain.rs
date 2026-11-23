use std::{
    any::Any,
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Sender, TrySendError};
use nsh_render::RenderError;
use serde_json::Value as JsonValue;

use crate::{
    EventSink, FrameSink, Message, RenderEvent, WgpuHandle, WgpuScene,
    target::{self, TargetCapabilities, TargetPreference},
    wgpu,
};

/// A Windows display adapter's Locally Unique Identifier: the per-boot
/// identity DXGI, D3D11 and D3D12 all agree on. A presenter that shares GPU
/// objects with the host (a D3D12 texture the host's D3D11 device opens by
/// its NT handle) only works when both devices run on the same adapter, so
/// the host's LUID pins the domain's adapter selection: no match is an
/// error, never a silent move to another GPU.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdapterLuid {
    /// The high 32 bits of the LUID (the Win32 `LUID::HighPart`, as bits).
    pub high: u32,
    /// The low 32 bits of the LUID (the Win32 `LUID::LowPart`).
    pub low: u32,
}

impl AdapterLuid {
    /// A LUID from its two halves; the signed Win32 `HighPart` is passed as
    /// its bit pattern (`as u32`).
    pub fn new(high: u32, low: u32) -> Self {
        Self { high, low }
    }
}

/// Configuration shared by all scenes in one device domain.
#[derive(Debug, Clone)]
pub struct WgpuOptions {
    /// The wgpu backends the domain may create its device on. A platform
    /// whose presenter interoperates with a specific graphics API pins it
    /// (Windows: `wgpu::Backends::DX12`, which a D3D11/Direct2D host can
    /// share textures with); the default leaves every native backend open.
    pub backends: wgpu::Backends,
    /// The adapter the domain must create its device on, as a Windows
    /// adapter LUID (`None`: wgpu's default selection). Creation then
    /// matches the enumerated adapters exactly and a missing match is an
    /// error, never a silent move to another GPU. Honored only on Windows;
    /// elsewhere a set value is logged once and ignored. The runtime pin
    /// from [`WgpuDeviceDomain::pin_adapter`] applies when this is `None`.
    pub adapter: Option<AdapterLuid>,
    /// Requested adapter power preference.
    pub power_preference: wgpu::PowerPreference,
    /// Required wgpu features.
    pub required_features: wgpu::Features,
    /// Required wgpu limits.
    pub required_limits: wgpu::Limits,
    /// Allow a CPU adapter.
    pub allow_software_adapter: bool,
    /// Maximum target allocation dimension. This is a quota, not a shader cap.
    pub max_side: u32,
    /// Maximum ordered updates waiting in each worker channel.
    pub update_capacity: usize,
    /// Bounds and pacing for device recovery after a failure.
    pub recovery: RecoveryOptions,
    /// The application's preference for the final render target. The domain
    /// resolves it once at creation into the capabilities it actually
    /// grants (`WgpuDeviceDomain::capabilities`); a preference it cannot
    /// grant is downgraded and reported with a reason, never silently
    /// substituted.
    pub target: TargetPreference,
    /// The domain-level frame-rate cap in frames per second, applied to
    /// every viewport without its own `frameRate` prop (`None`: every
    /// vsync). The domain asks the platform's clock for the highest rate
    /// among its visible viewports, and each worker also skips a tick that
    /// arrives sooner than its own cap.
    pub frame_rate: Option<u32>,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            backends: wgpu::Backends::PRIMARY,
            adapter: None,
            power_preference: wgpu::PowerPreference::HighPerformance,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            allow_software_adapter: false,
            max_side: 8192,
            update_capacity: 4096,
            recovery: RecoveryOptions::default(),
            target: TargetPreference::default(),
            frame_rate: None,
        }
    }
}

/// Bounds and pacing for one worker's device recovery.
///
/// A failure (a lost device, a failing `setup`, a failed frame completion)
/// restarts the worker's device generation: `teardown`, a fresh adapter and
/// device, then `setup` again. Attempts within one restart are bounded by
/// `max_attempts` and spaced by an exponential backoff; a restart whose
/// generation died before `stable_for` counts against the same budget, so a
/// device that dies immediately after every recovery stops the worker with
/// one terminal error instead of spinning.
#[derive(Debug, Clone, Copy)]
pub struct RecoveryOptions {
    /// Maximum acquire/setup attempts per restart, and maximum restarts
    /// without a stable generation in between.
    pub max_attempts: u32,
    /// The wait before the second attempt, doubling between attempts.
    pub initial_backoff: Duration,
    /// The cap on the exponential backoff.
    pub max_backoff: Duration,
}

impl Default for RecoveryOptions {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            initial_backoff: Duration::from_millis(80),
            max_backoff: Duration::from_millis(1280),
        }
    }
}

impl RecoveryOptions {
    /// The wait before attempt `attempt` (1-based); the first attempt is
    /// immediate, then the backoff doubles up to `max_backoff`.
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        if attempt <= 1 {
            return Duration::ZERO;
        }
        let shift = (attempt - 2).min(20);
        self.initial_backoff
            .saturating_mul(1 << shift)
            .min(self.max_backoff)
    }

    /// A generation alive at least this long proves the restart stable and
    /// resets the restart budget.
    pub(crate) fn stable_for(&self) -> Duration {
        self.max_backoff.saturating_mul(8)
    }
}

/// One AppView's shared adapter, device, queue and typed resource cache.
///
/// Creation is lazy and runs on a scene worker. Other scene workers
/// may wait for initialization; the platform UI thread never touches this
/// blocking path. A recovery replaces the device and bumps the generation;
/// the domain itself — and its identity — survives.
#[derive(Clone)]
pub struct WgpuDeviceDomain {
    inner: Arc<DomainInner>,
}

type ResourceKey = Arc<str>;
type SharedResource = Arc<dyn Any + Send + Sync>;
/// Resources are tagged with the device generation that created them: any
/// entry from an older generation is stale and rebuilt on next access.
type ResourceCache = HashMap<ResourceKey, (u64, SharedResource)>;
/// Called after the highest frame-rate cap among visible viewports changes.
type FrameRateListener = Arc<dyn Fn() + Send + Sync>;

struct DomainInner {
    id: u64,
    options: WgpuOptions,
    /// The adapter LUID chosen at runtime: the first viewport to learn its
    /// host's adapter pins it here (`WgpuDeviceDomain::pin_adapter`), so a
    /// domain registered before any window exists still lands its device on
    /// the host's GPU. `WgpuOptions::adapter`, when set, wins over this.
    adapter_pin: Mutex<Option<AdapterLuid>>,
    /// The final-target capabilities granted for `options.target`, resolved
    /// once at creation.
    capabilities: TargetCapabilities,
    /// Why each requested target capability was downgraded, in the stable
    /// order `target::resolve` reports them.
    downgrades: Vec<&'static str>,
    state: Mutex<DomainState>,
    ready: Condvar,
    resources: Mutex<ResourceCache>,
    /// Bumped on every successful device creation; the first device is 1.
    generation: AtomicU64,
    /// The highest generation whose device reported itself lost (0: none).
    lost_generation: AtomicU64,
    lost_details: Mutex<Option<LostNotice>>,
    /// The domain's logical frame clock: the platform's display links drive
    /// it, and it fans one tick out to every visible worker.
    clock: Mutex<DomainClock>,
    /// Called after the highest frame-rate cap among visible viewports
    /// changes, so the platform's clocks can re-arm their display links.
    rate_listeners: Mutex<Vec<(u64, FrameRateListener)>>,
}

/// A worker subscribed to the domain's clock.
struct ClockSubscriber {
    token: u64,
    sender: Sender<Message>,
    /// Whether the worker's viewport is visible: an invisible one receives
    /// no ticks, so a hidden viewport costs no wakeups.
    visible: bool,
    /// The worker's effective frame-rate cap (`None`: every vsync).
    frame_rate: Option<u32>,
}

/// The clock state shared by every worker of the domain.
#[derive(Default)]
struct DomainClock {
    subscribers: Vec<ClockSubscriber>,
    /// The last fanned-out tick's timestamp: a callback at or before it
    /// belongs to an already-seen vsync (several display links fire per
    /// display refresh, all with the same timestamp) and is dropped.
    last_tick: Option<f64>,
    /// The aggregate last pushed to the rate listeners.
    rate: Option<u32>,
    next_token: u64,
}

impl DomainClock {
    /// The highest frame-rate cap among the visible viewports (`None`: at
    /// least one is uncapped, so the display link runs at the screen's
    /// rate). No visible viewport: no link runs, the value is moot.
    fn max_frame_rate(&self) -> Option<u32> {
        let mut max = None;
        for subscriber in self.subscribers.iter().filter(|s| s.visible) {
            let rate = subscriber.frame_rate?;
            max = Some(max.map_or(rate, |m: u32| m.max(rate)));
        }
        max
    }

    /// Recomputes the aggregate cap; whether it changed.
    fn rate_changed(&mut self) -> bool {
        let rate = self.max_frame_rate();
        std::mem::replace(&mut self.rate, rate) != rate
    }
}

/// One device-loss report, stored by the lost callback for the workers.
#[derive(Debug, Clone)]
pub(crate) struct LostNotice {
    pub(crate) generation: u64,
    pub(crate) reason: wgpu::DeviceLostReason,
    pub(crate) message: String,
}

enum DomainState {
    Empty,
    Creating,
    Ready(SharedDevice),
    Failed(RenderError),
}

#[derive(Clone)]
struct SharedDevice {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    adapter: wgpu::AdapterInfo,
    /// The LUID of the adapter this device runs on (Windows only; `None`
    /// elsewhere and for a non-D3D12 device).
    adapter_luid: Option<AdapterLuid>,
    generation: u64,
}

impl WgpuDeviceDomain {
    /// Creates a lazy domain. No GPU work happens on the calling thread.
    pub fn new(options: WgpuOptions) -> Self {
        static NEXT_ID: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
        let id = NEXT_ID
            .get_or_init(|| std::sync::atomic::AtomicU64::new(1))
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (capabilities, downgrades) =
            target::resolve(options.target, options.max_side, target::platform_format());
        Self {
            inner: Arc::new(DomainInner {
                id,
                options,
                adapter_pin: Mutex::new(None),
                capabilities,
                downgrades,
                state: Mutex::new(DomainState::Empty),
                ready: Condvar::new(),
                resources: Mutex::new(HashMap::new()),
                generation: AtomicU64::new(0),
                lost_generation: AtomicU64::new(0),
                lost_details: Mutex::new(None),
                clock: Mutex::new(DomainClock::default()),
                rate_listeners: Mutex::new(Vec::new()),
            }),
        }
    }

    /// A process-unique identifier useful for diagnostics and cache scoping.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Starts a scene that shares this domain's device and resource cache.
    pub fn spawn<S: WgpuScene>(
        &self,
        scene: S,
        frame_sink: FrameSink,
        event_sink: EventSink,
    ) -> WgpuHandle {
        crate::spawn(self.clone(), scene, frame_sink, event_sink)
    }

    /// Pins the domain's device to the host window's adapter; returns the
    /// LUID the domain will actually use.
    ///
    /// The first viewport to learn its host's adapter calls this before its
    /// worker creates a device; every later viewport gets the established
    /// pin back, and one whose host adapter differs must degrade itself
    /// (the Windows presenter falls back to CPU readback) rather than move
    /// the shared device. An explicit `WgpuOptions::adapter` wins over any
    /// runtime pin. When a device already exists — created before any pin
    /// arrived — its actual adapter becomes the pin, so a later restart
    /// never switches GPUs mid-flight.
    pub fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        if let Some(pinned) = self.inner.options.adapter {
            return pinned;
        }
        let mut pin = lock(&self.inner.adapter_pin);
        if let Some(pinned) = *pin {
            return pinned;
        }
        let decided = match &*lock(&self.inner.state) {
            // A device created before any pin belongs to whatever adapter
            // the default selection picked; pinning to anything else would
            // swap GPUs at the next restart.
            DomainState::Ready(shared) => shared.adapter_luid.unwrap_or(luid),
            _ => luid,
        };
        *pin = Some(decided);
        decided
    }

    /// One display callback from the platform's clock, in seconds on the
    /// platform's monotonic clock (on macOS, the `CADisplayLink`
    /// timestamp), with this vsync's period in seconds.
    ///
    /// The domain is the single logical clock: a callback at or before the
    /// last fanned-out timestamp belongs to an already-seen vsync (several
    /// display links fire per display refresh) and is dropped; every other
    /// is fanned out as one `Tick` — same timestamp, same interval — to
    /// every visible worker subscribed to the domain. An invisible
    /// viewport receives no ticks, so a hidden one costs no wakeups.
    pub fn tick(&self, now: f64, interval: f64) {
        let mut dead = Vec::new();
        let queued_at = Instant::now();
        let changed = {
            let mut clock = lock(&self.inner.clock);
            if clock.last_tick.is_some_and(|last| now <= last) {
                return;
            }
            clock.last_tick = Some(now);
            for subscriber in &clock.subscribers {
                if !subscriber.visible {
                    continue;
                }
                match subscriber.sender.try_send(Message::Tick {
                    now,
                    interval,
                    queued_at,
                }) {
                    // A full channel already holds a newer tick's work; the
                    // worker collapses queued ticks into one frame.
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => dead.push(subscriber.token),
                }
            }
            if dead.is_empty() {
                false
            } else {
                clock
                    .subscribers
                    .retain(|subscriber| !dead.contains(&subscriber.token));
                clock.rate_changed()
            }
        };
        if changed {
            self.notify_rate_changed();
        }
    }

    /// The highest frame-rate cap among the domain's visible viewports
    /// (`None`: one is uncapped, so the platform's clock runs at the
    /// display's rate). The platform asks for this rate on every display
    /// link it arms; workers still skip ticks sooner than their own cap.
    pub fn max_frame_rate(&self) -> Option<u32> {
        lock(&self.inner.clock).max_frame_rate()
    }

    /// Registers `listener` for changes to [`Self::max_frame_rate`];
    /// returns its id for [`Self::remove_frame_rate_listener`]. The
    /// listener runs on the thread the change was made on, after the
    /// change, and must not call back into the domain synchronously.
    pub fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        static NEXT_LISTENER: AtomicU64 = AtomicU64::new(1);
        let id = NEXT_LISTENER.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.rate_listeners).push((id, listener));
        id
    }

    /// Removes the frame-rate listener with `id`.
    pub fn remove_frame_rate_listener(&self, id: u64) {
        lock(&self.inner.rate_listeners).retain(|(listener, _)| *listener != id);
    }

    /// Runs the registered frame-rate listeners.
    fn notify_rate_changed(&self) {
        let listeners = lock(&self.inner.rate_listeners).clone();
        for (_, listener) in listeners {
            listener();
        }
    }

    /// Subscribes a worker's channel to the clock; returns its token. The
    /// subscription starts visible with the domain-level cap.
    pub(crate) fn clock_subscribe(&self, sender: Sender<Message>) -> u64 {
        let (token, changed) = {
            let mut clock = lock(&self.inner.clock);
            clock.next_token += 1;
            let token = clock.next_token;
            clock.subscribers.push(ClockSubscriber {
                token,
                sender,
                visible: true,
                frame_rate: self.inner.options.frame_rate,
            });
            (token, clock.rate_changed())
        };
        if changed {
            self.notify_rate_changed();
        }
        token
    }

    /// Gates a worker's ticks: while `visible` is false the worker receives
    /// none. Sent along with the `Visible` message the worker gets itself.
    pub(crate) fn clock_set_visible(&self, token: u64, visible: bool) {
        let changed = {
            let mut clock = lock(&self.inner.clock);
            let Some(subscriber) = clock.subscribers.iter_mut().find(|s| s.token == token) else {
                return;
            };
            if subscriber.visible == visible {
                return;
            }
            subscriber.visible = visible;
            clock.rate_changed()
        };
        if changed {
            self.notify_rate_changed();
        }
    }

    /// Records a worker's effective frame-rate cap for the aggregate the
    /// platform asks for.
    pub(crate) fn clock_set_frame_rate(&self, token: u64, frame_rate: Option<u32>) {
        let changed = {
            let mut clock = lock(&self.inner.clock);
            let Some(subscriber) = clock.subscribers.iter_mut().find(|s| s.token == token) else {
                return;
            };
            if subscriber.frame_rate == frame_rate {
                return;
            }
            subscriber.frame_rate = frame_rate;
            clock.rate_changed()
        };
        if changed {
            self.notify_rate_changed();
        }
    }

    /// Sends `Wake` to every worker, including invisible ones (which
    /// receive no ticks): a lost or replaced device is noticed by a blocked
    /// worker at once instead of on its next tick.
    fn wake_workers(&self) {
        let clock = lock(&self.inner.clock);
        for subscriber in &clock.subscribers {
            if let Err(error) = subscriber.sender.try_send(Message::Wake) {
                log::debug!(
                    "render device domain {} cannot wake a worker: {error}",
                    self.inner.id
                );
            }
        }
    }

    /// Diagnostics: destroys the domain's current device, as a real device
    /// loss would. Returns false when no device exists yet. Workers notice
    /// through the same lost notice and `Wake` as a real loss.
    #[doc(hidden)]
    pub fn force_device_lost(&self) -> bool {
        let shared = {
            let state = lock(&self.inner.state);
            match &*state {
                DomainState::Ready(shared) => shared.clone(),
                _ => return false,
            }
        };
        shared.device.destroy();
        // `Device::poll` would deliver the lost callback, but a hidden
        // worker blocks and never polls: record the notice and wake every
        // worker directly, so a hidden viewport recovers too.
        *lock(&self.inner.lost_details) = Some(LostNotice {
            generation: shared.generation,
            reason: wgpu::DeviceLostReason::Destroyed,
            message: "the device was destroyed through the domain's diagnostic".to_owned(),
        });
        self.inner
            .lost_generation
            .fetch_max(shared.generation, Ordering::Release);
        self.wake_workers();
        true
    }

    pub(crate) fn options(&self) -> &WgpuOptions {
        &self.inner.options
    }

    /// The generation of the domain's current device (0 before the first).
    pub(crate) fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Whether the device of `generation` reported itself lost.
    pub(crate) fn device_lost_since(&self, generation: u64) -> bool {
        self.inner.lost_generation.load(Ordering::Acquire) >= generation
    }

    /// The stored loss report for `generation`, if that is the one recorded.
    pub(crate) fn lost_details(&self, generation: u64) -> Option<LostNotice> {
        let details = lock(&self.inner.lost_details);
        details
            .clone()
            .filter(|notice| notice.generation == generation)
    }

    /// The final-target capabilities this domain grants, resolved once from
    /// `WgpuOptions::target` at creation.
    pub fn capabilities(&self) -> TargetCapabilities {
        self.inner.capabilities
    }

    /// Why each requested target capability was downgraded (empty: the
    /// preference was granted in full), in the stable order
    /// `target::resolve` reports them.
    pub fn target_downgrades(&self) -> &[&'static str] {
        &self.inner.downgrades
    }

    /// The final target format: the granted capabilities' format, which is
    /// the platform's presentation format.
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.inner.capabilities.format
    }

    /// Returns a context for the domain's current device, replacing the
    /// device when it is the one the caller is restarting from.
    ///
    /// `previous_generation` is the caller's current device generation, or 0
    /// for a first acquisition. A domain already past it hands out a context
    /// for the existing newer device, unless that device was reported lost; a
    /// domain still on the caller's generation transitions to `Creating` and
    /// this call builds the next generation. Concurrent callers wait: exactly
    /// one of them creates the new device.
    pub(crate) fn acquire(
        &self,
        previous_generation: u64,
        event_sink: EventSink,
    ) -> Result<WgpuContext, RenderError> {
        let mut state = lock(&self.inner.state);
        loop {
            match &*state {
                DomainState::Ready(shared) => {
                    // Never hand out a device known to be lost.
                    if shared.generation > previous_generation
                        && !self.device_lost_since(shared.generation)
                    {
                        return Ok(self.context_for(shared, event_sink));
                    }
                    *state = DomainState::Creating;
                    break;
                }
                DomainState::Failed(error) => {
                    log::info!(
                        "render device domain {} retrying after: {error}",
                        self.inner.id
                    );
                    *state = DomainState::Creating;
                    break;
                }
                DomainState::Empty => {
                    *state = DomainState::Creating;
                    break;
                }
                DomainState::Creating => {
                    state = self
                        .inner
                        .ready
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        drop(state);

        let pin = self
            .inner
            .options
            .adapter
            .or_else(|| *lock(&self.inner.adapter_pin));
        let created = create_device(self.options(), pin);
        let mut state = lock(&self.inner.state);
        match created {
            Ok(mut shared) => {
                let generation = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
                shared.generation = generation;
                // wgpu fires this callback from `Device::poll` once the
                // device is lost; the workers poll it every frame and pick
                // the notice up, so detection never blocks a worker. A
                // hidden worker blocks and never polls, so the callback
                // also wakes every worker directly.
                let inner = Arc::downgrade(&self.inner);
                shared
                    .device
                    .set_device_lost_callback(move |reason, message| {
                        if let Some(inner) = inner.upgrade() {
                            *lock(&inner.lost_details) = Some(LostNotice {
                                generation,
                                reason,
                                message,
                            });
                            inner
                                .lost_generation
                                .fetch_max(generation, Ordering::Release);
                            WgpuDeviceDomain {
                                inner: inner.clone(),
                            }
                            .wake_workers();
                        }
                    });
                // Entries from older generations belong to dead devices.
                lock(&self.inner.resources).retain(|_, (cached, _)| *cached == generation);
                *state = DomainState::Ready(shared.clone());
                self.inner.ready.notify_all();
                // A new generation exists: hidden workers holding an older
                // one wake and adopt it instead of waiting for their next
                // tick.
                self.wake_workers();
                log::info!(
                    "render device domain {} generation {generation}: backend={:?} adapter={}",
                    self.inner.id,
                    shared.adapter.backend,
                    shared.adapter.name,
                );
                Ok(self.context_for(&shared, event_sink))
            }
            Err(error) => {
                *state = DomainState::Failed(error.clone());
                self.inner.ready.notify_all();
                Err(error)
            }
        }
    }

    fn context_for(&self, shared: &SharedDevice, event_sink: EventSink) -> WgpuContext {
        WgpuContext {
            device: shared.device.clone(),
            queue: shared.queue.clone(),
            adapter: shared.adapter.clone(),
            adapter_luid: shared.adapter_luid,
            generation: shared.generation,
            domain: self.clone(),
            event_sink,
            scale_factor: Arc::new(AtomicU32::new(1.0_f32.to_bits())),
        }
    }
}

/// The shared wgpu context supplied to a scene.
#[derive(Clone)]
pub struct WgpuContext {
    /// The device shared by all scenes in this domain.
    pub device: Arc<wgpu::Device>,
    /// The queue shared by all scenes in this domain.
    pub queue: Arc<wgpu::Queue>,
    /// The selected adapter.
    pub adapter: wgpu::AdapterInfo,
    /// The LUID of the adapter this device runs on (Windows only).
    adapter_luid: Option<AdapterLuid>,
    /// The device generation this context belongs to. It starts at 1 and is
    /// bumped on every device restart; contexts, target pools and frames of
    /// an older generation are stale and must be rebuilt or dropped.
    pub generation: u64,
    domain: WgpuDeviceDomain,
    event_sink: EventSink,
    /// The viewport's logical-to-physical scale, as `f32` bits.
    scale_factor: Arc<AtomicU32>,
}

impl WgpuContext {
    /// The shared domain identifier.
    pub fn domain_id(&self) -> u64 {
        self.domain.id()
    }

    /// The LUID of the adapter this context's device runs on (`None` off
    /// Windows, or when the device is not a D3D12 one).
    pub fn adapter_luid(&self) -> Option<AdapterLuid> {
        self.adapter_luid
    }

    /// The final-target capabilities the domain grants
    /// (`WgpuDeviceDomain::capabilities`).
    pub fn capabilities(&self) -> TargetCapabilities {
        self.domain.capabilities()
    }

    /// The final target format: the granted capabilities' format
    /// (`WgpuDeviceDomain::target_format`).
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.domain.target_format()
    }

    /// Emits an application event to the platform adapter.
    pub fn emit(&self, name: impl Into<Arc<str>>, data: JsonValue) {
        (self.event_sink)(RenderEvent::Business {
            name: name.into(),
            data,
        });
    }

    /// The viewport's scale factor: how many physical texels one logical
    /// input point covers (1.0 until the host reports otherwise). Multiply
    /// a logical pointer position by it to get physical texel coordinates.
    pub fn scale_factor(&self) -> f32 {
        f32::from_bits(self.scale_factor.load(Ordering::Relaxed))
    }

    /// Sets the viewport's scale factor; called by the worker, which
    /// re-applies the host-reported value to every generation's context.
    pub(crate) fn set_scale_factor(&self, scale_factor: f32) {
        self.scale_factor
            .store(scale_factor.to_bits(), Ordering::Relaxed);
    }

    /// Returns a domain-wide typed resource, creating it once on a scene worker.
    ///
    /// A key is the cache identity, valid for the context's device generation:
    /// after a device restart the next call rebuilds the resource on the new
    /// device instead of handing back one of the dead device. Reusing a key
    /// with a different Rust type is an error rather than a failed downcast
    /// or silent resource replacement.
    pub fn shared_resource<T: Any + Send + Sync>(
        &self,
        key: &'static str,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        let cache_key = Arc::<str>::from(key);
        let mut resources = lock(&self.domain.inner.resources);
        if let Some((generation, resource)) = resources.get(&cache_key) {
            if *generation == self.generation {
                return resource.clone().downcast::<T>().map_err(|_| {
                    RenderError::invalid(format!("shared resource `{key}` changed type"))
                });
            }
            if *generation > self.generation {
                // A newer generation already rebuilt this key. This context is
                // stale and its worker is restarting; build an uncached
                // resource rather than evicting the newer generation's entry.
                return Ok(Arc::new(create()?));
            }
            // Stale entry from a superseded device: rebuild it below.
        }
        // Scene workers may wait here while another scene creates a pipeline;
        // no platform UI thread holds or waits for this lock.
        let resource = Arc::new(create()?);
        resources.insert(cache_key, (self.generation, resource.clone()));
        Ok(resource)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn create_device(
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<SharedDevice, RenderError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: options.backends,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = select_adapter(&instance, options, pin)?;
    if !options.allow_software_adapter && adapter.get_info().device_type == wgpu::DeviceType::Cpu {
        return Err(RenderError::unavailable(
            "only a software wgpu adapter is available",
        ));
    }
    let required_limits = options
        .required_limits
        .clone()
        .using_resolution(adapter.limits());
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("nsh-render shared device"),
        required_features: options.required_features,
        required_limits,
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        ..Default::default()
    }))
    .map_err(|error| RenderError::unavailable(format!("cannot create a wgpu device: {error}")))?;
    let adapter_luid = verify_device_adapter(&device, pin)?;
    Ok(SharedDevice {
        device: Arc::new(device),
        queue: Arc::new(queue),
        adapter: adapter.get_info(),
        adapter_luid,
        // Assigned by `acquire`, which owns generation accounting.
        generation: 0,
    })
}

/// The default adapter selection, without a pin.
fn request_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
) -> Result<wgpu::Adapter, RenderError> {
    pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: options.power_preference,
        ..Default::default()
    }))
    .map_err(|error| RenderError::unavailable(format!("no wgpu adapter: {error}")))
}

/// Picks the adapter for a new device. Without a pin this is wgpu's usual
/// selection. With one the adapters of the configured backends are
/// enumerated and the one whose DXGI LUID matches exactly is taken; no
/// match is an error — never a silent move to another GPU, which a
/// cross-API shared texture could never reach.
#[cfg(target_os = "windows")]
fn select_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<wgpu::Adapter, RenderError> {
    let Some(luid) = pin else {
        return request_adapter(instance, options);
    };
    for adapter in pollster::block_on(instance.enumerate_adapters(options.backends)) {
        if windows_adapter_luid(&adapter) == Some(luid) {
            return Ok(adapter);
        }
    }
    Err(RenderError::unavailable(format!(
        "no wgpu adapter matches the host adapter's LUID {luid:?}"
    )))
}

/// Off Windows an adapter LUID means nothing (only the Windows presenter
/// ever sets one): log once and take the default path, so a cross-platform
/// application can pass its Windows pin unconditionally.
#[cfg(not(target_os = "windows"))]
fn select_adapter(
    instance: &wgpu::Instance,
    options: &WgpuOptions,
    pin: Option<AdapterLuid>,
) -> Result<wgpu::Adapter, RenderError> {
    if pin.is_some() {
        static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            log::warn!("an adapter LUID pin is honored only on Windows; using the default adapter");
        }
    }
    request_adapter(instance, options)
}

/// The DXGI LUID of a wgpu adapter, if it is a D3D12 one. Only a D3D12
/// adapter can match a pin: a Vulkan device cannot share an NT handle with
/// the host's D3D11 device.
#[cfg(target_os = "windows")]
fn windows_adapter_luid(adapter: &wgpu::Adapter) -> Option<AdapterLuid> {
    // SAFETY: the HAL guard lives until the LUID (a plain value) is read.
    let hal = unsafe { adapter.as_hal::<wgpu::hal::api::Dx12>() }?;
    // `DxgiAdapter` derefs to `IDXGIAdapter3`, whose parent chain has
    // `GetDesc1`.
    // SAFETY: a COM call on the live adapter.
    let desc = unsafe { hal.raw_adapter().GetDesc1() }.ok()?;
    Some(AdapterLuid::new(
        desc.AdapterLuid.HighPart as u32,
        desc.AdapterLuid.LowPart,
    ))
}

/// The LUID of the adapter a freshly created device landed on, and a check
/// that it is the pinned one: a D3D12 device created from a matched adapter
/// must agree, and a disagreement means the selection did not hold.
#[cfg(target_os = "windows")]
fn verify_device_adapter(
    device: &wgpu::Device,
    pin: Option<AdapterLuid>,
) -> Result<Option<AdapterLuid>, RenderError> {
    // SAFETY: the HAL guard lives until the LUID (a plain value) is read.
    let luid = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.map(|hal| {
        // SAFETY: a plain getter on the live device.
        let luid = unsafe { hal.raw_device().GetAdapterLuid() };
        AdapterLuid::new(luid.HighPart as u32, luid.LowPart)
    });
    if let (Some(pinned), Some(actual)) = (pin, luid)
        && pinned != actual
    {
        return Err(RenderError::unavailable(format!(
            "the device landed on adapter {actual:?}, not the pinned {pinned:?}"
        )));
    }
    Ok(luid)
}

/// Off Windows there is no adapter LUID to report or verify.
#[cfg(not(target_os = "windows"))]
fn verify_device_adapter(
    _device: &wgpu::Device,
    _pin: Option<AdapterLuid>,
) -> Result<Option<AdapterLuid>, RenderError> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> EventSink {
        Arc::new(|_| {})
    }

    fn software_domain() -> WgpuDeviceDomain {
        WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        })
    }

    #[test]
    fn concurrent_scenes_share_device_queue_and_typed_resources() {
        let domain = software_domain();
        let mut workers = Vec::new();
        for _ in 0..4 {
            let domain = domain.clone();
            workers.push(std::thread::spawn(move || {
                let cx = domain.acquire(0, sink()).expect("a real test adapter");
                let resource = cx
                    .shared_resource("test-resource", || Ok::<_, RenderError>(42_u32))
                    .unwrap();
                (cx, resource)
            }));
        }
        let contexts: Vec<_> = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect();
        let mismatch = contexts[0].0.shared_resource("test-resource", || {
            Ok::<_, RenderError>("wrong type".to_owned())
        });
        assert!(mismatch.is_err());
        for (cx, resource) in &contexts[1..] {
            assert!(Arc::ptr_eq(&contexts[0].0.device, &cx.device));
            assert!(Arc::ptr_eq(&contexts[0].0.queue, &cx.queue));
            assert!(Arc::ptr_eq(&contexts[0].1, resource));
            assert_eq!(contexts[0].0.domain_id(), cx.domain_id());
        }
    }

    #[test]
    fn capabilities_track_the_domain_options() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            max_side: 1024,
            target: TargetPreference {
                sample_count: 4,
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(domain.capabilities().max_size, 1024);
        assert_eq!(domain.capabilities().format, domain.target_format());
        assert_eq!(domain.target_downgrades(), ["msaa-not-implemented"]);
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        assert_eq!(domain.capabilities().max_size, domain.options().max_side);
        assert!(domain.target_downgrades().is_empty());
    }

    #[test]
    fn pin_adapter_is_set_once_and_an_explicit_option_wins() {
        let host = AdapterLuid::new(1, 2);
        let other = AdapterLuid::new(3, 4);
        let domain = WgpuDeviceDomain::new(WgpuOptions::default());
        assert_eq!(domain.pin_adapter(host), host);
        // A later viewport on a different adapter does not move the pin.
        assert_eq!(domain.pin_adapter(other), host);
        // An explicit `WgpuOptions::adapter` wins over any runtime pin.
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            adapter: Some(other),
            ..Default::default()
        });
        assert_eq!(domain.pin_adapter(host), other);
    }

    #[test]
    fn cloned_domains_keep_identity_and_new_domains_do_not() {
        let first = WgpuDeviceDomain::new(WgpuOptions::default());
        let second = first.clone();
        assert_eq!(first.id(), second.id());
        assert_ne!(
            first.id(),
            WgpuDeviceDomain::new(WgpuOptions::default()).id()
        );
    }

    #[test]
    fn restarts_bump_the_generation_monotonically() {
        let domain = software_domain();
        let first = domain.acquire(0, sink()).expect("a real test adapter");
        assert_eq!(first.generation, 1);
        // A fresh caller adopts the current device instead of recreating it.
        let adopted = domain.acquire(0, sink()).unwrap();
        assert_eq!(adopted.generation, 1);
        assert!(Arc::ptr_eq(&first.device, &adopted.device));
        // Restarting from the current generation replaces the device.
        let second = domain.acquire(first.generation, sink()).unwrap();
        assert_eq!(second.generation, 2);
        assert!(!Arc::ptr_eq(&first.device, &second.device));
        // A worker still on generation 1 adopts generation 2; the domain's
        // device is not created twice.
        let late = domain.acquire(first.generation, sink()).unwrap();
        assert_eq!(late.generation, 2);
        assert!(Arc::ptr_eq(&second.device, &late.device));
        let third = domain.acquire(second.generation, sink()).unwrap();
        assert_eq!(third.generation, 3);
        assert_eq!(domain.current_generation(), 3);
    }

    #[test]
    fn resources_are_rebuilt_for_a_new_generation() {
        let domain = software_domain();
        let first = domain.acquire(0, sink()).expect("a real test adapter");
        let built = AtomicU64::new(0);
        let one = first
            .shared_resource("test-resource", || {
                Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
            })
            .unwrap();
        assert_eq!(*one, 0);
        // Same generation: the cached resource is shared.
        let again = first
            .shared_resource("test-resource", || {
                Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
            })
            .unwrap();
        assert!(Arc::ptr_eq(&one, &again));
        // A new device generation invalidates the cache: the resource is
        // rebuilt instead of handing back one of the superseded device.
        let second = domain.acquire(first.generation, sink()).unwrap();
        let two = second
            .shared_resource("test-resource", || {
                Ok::<_, RenderError>(built.fetch_add(1, Ordering::Relaxed))
            })
            .unwrap();
        assert_eq!(*two, 1);
        assert!(!Arc::ptr_eq(&one, &two));
        assert_eq!(built.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn destroying_the_device_posts_a_loss_notice() {
        let domain = software_domain();
        let cx = domain.acquire(0, sink()).expect("a real test adapter");
        assert!(!domain.device_lost_since(cx.generation));
        cx.device.destroy();
        // The lost callback fires from `Device::poll`.
        for _ in 0..500 {
            let _ = cx.device.poll(wgpu::PollType::Poll);
            if domain.device_lost_since(cx.generation) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(domain.device_lost_since(cx.generation));
        let notice = domain.lost_details(cx.generation).expect("loss details");
        assert_eq!(notice.reason, wgpu::DeviceLostReason::Destroyed);
    }

    #[test]
    fn recovery_backoff_doubles_up_to_its_cap() {
        let recovery = RecoveryOptions {
            max_attempts: 6,
            initial_backoff: Duration::from_millis(80),
            max_backoff: Duration::from_millis(300),
        };
        let delays: Vec<_> = (1..=6).map(|attempt| recovery.backoff(attempt)).collect();
        assert_eq!(
            delays,
            [
                Duration::ZERO,
                Duration::from_millis(80),
                Duration::from_millis(160),
                Duration::from_millis(300),
                Duration::from_millis(300),
                Duration::from_millis(300),
            ]
        );
    }
}
