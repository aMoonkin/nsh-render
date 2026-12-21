//! The shared device domain: identity, state and lifecycle.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::sync::{
    Arc, Condvar, Mutex, OnceLock,
    atomic::{AtomicU64, Ordering},
};

use nsh_render_core::{FrameFormat, RenderError, SourceCapabilities, Targets};

use crate::capabilities::{self, TargetCapabilities};
use crate::clock::{DomainClock, FrameRateListener, WakeListener};
use crate::device::adapter::{self, AdapterLuid};
use crate::device::cache::{ResourceCache, ResourceLoader};
use crate::device::context::WgpuContext;
use crate::device::lock;
use crate::device::loss::LostNotice;
use crate::device::options::WgpuOptions;
use crate::{EventSink, FrameOutlet, WgpuHandle, WgpuScene};

/// One AppView's shared adapter, device, queue and typed resource cache.
///
/// Creation is lazy and runs on a scene worker. Other scene workers
/// may wait for initialization; the platform UI thread never touches this
/// blocking path. A recovery replaces the device and bumps the generation;
/// the domain itself — and its identity — survives.
#[derive(Clone)]
pub struct WgpuDeviceDomain {
    pub(crate) inner: Arc<DomainInner>,
}

pub(crate) struct DomainInner {
    pub(crate) id: u64,
    pub(crate) options: WgpuOptions,
    /// The adapter LUID chosen at runtime: the first viewport to learn its
    /// host's adapter pins it here (`WgpuDeviceDomain::pin_adapter`), so a
    /// domain registered before any window exists still lands its device on
    /// the host's GPU. `WgpuOptions::adapter`, when set, wins over this.
    pub(crate) adapter_pin: Mutex<Option<AdapterLuid>>,
    /// The final-target capabilities granted for `options.target`: resolved
    /// provisionally at creation and re-resolved from the adapter's real
    /// formats before the first device is handed out.
    pub(crate) grant: Mutex<CapabilityGrant>,
    /// The presenter's preferred SDR target format, set before the device is
    /// created or updated on a late DMA-BUF format fallback.
    pub(crate) sdr_format: Mutex<Option<FrameFormat>>,
    /// The display-advertised DRM format modifiers keyed by frame format,
    /// set by a Linux presenter before attach.
    #[cfg(target_os = "linux")]
    pub(crate) dmabuf_modifiers: Mutex<HashMap<FrameFormat, Vec<u64>>>,
    pub(crate) state: Mutex<DomainState>,
    pub(crate) ready: Condvar,
    pub(crate) resources: Mutex<ResourceCache>,
    /// The bounded pool that builds async resources. Started lazily on the
    /// first `shared_resource_async` request.
    pub(crate) loader: OnceLock<ResourceLoader>,
    /// Bumped on every successful device creation; the first device is 1.
    pub(crate) generation: AtomicU64,
    /// The highest generation whose device reported itself lost (0: none).
    pub(crate) lost_generation: AtomicU64,
    pub(crate) lost_details: Mutex<Option<LostNotice>>,
    /// The domain's logical frame clock: the platform's display links drive
    /// it, and it fans one tick out to every visible worker.
    pub(crate) clock: Mutex<DomainClock>,
    /// Called after the highest frame-rate cap among visible viewports
    /// changes, so the platform's clocks can re-arm their display links.
    pub(crate) rate_listeners: Mutex<Vec<(u64, FrameRateListener)>>,
    /// Called when the domain goes from having no viewport that needs a
    /// tick to having one, so a platform clock that paused its display link
    /// for an idle domain resumes it without waiting for the next vsync.
    pub(crate) wake_listeners: Mutex<Vec<(u64, WakeListener)>>,
}

pub(crate) enum DomainState {
    Empty,
    Creating,
    Ready(SharedDevice),
    Failed(RenderError),
}

#[derive(Clone)]
pub(crate) struct SharedDevice {
    pub(crate) device: Arc<wgpu::Device>,
    pub(crate) queue: Arc<wgpu::Queue>,
    pub(crate) adapter: wgpu::AdapterInfo,
    /// The LUID of the adapter this device runs on (Windows only; `None`
    /// elsewhere and for a non-D3D12 device).
    pub(crate) adapter_luid: Option<AdapterLuid>,
    /// The target formats and sample counts the adapter can render.
    pub(crate) support: capabilities::TargetSupport,
    pub(crate) generation: u64,
    /// Serialises queue submissions on Linux so a queued external signal
    /// semaphore cannot be stolen by a sibling worker's submission.
    #[cfg(target_os = "linux")]
    pub(crate) submit_lock: Arc<Mutex<()>>,
}

/// The capabilities a domain grants, and why each requested one was
/// downgraded.
pub(crate) struct CapabilityGrant {
    pub(crate) capabilities: TargetCapabilities,
    pub(crate) downgrades: Vec<&'static str>,
}

impl WgpuDeviceDomain {
    /// Creates a lazy domain. No GPU work happens on the calling thread.
    pub fn new(options: WgpuOptions) -> Self {
        static NEXT_ID: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
        let id = NEXT_ID
            .get_or_init(|| std::sync::atomic::AtomicU64::new(1))
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        // Before an adapter exists, resolve against what the platform's
        // presenters declare; `acquire` re-resolves from the real adapter.
        let (capabilities, downgrades) = capabilities::resolve(
            options.target,
            options.max_side,
            capabilities::TargetSupport::platform(),
            None,
        );
        let memory_budget = options.memory_budget;
        Self {
            inner: Arc::new(DomainInner {
                id,
                options,
                adapter_pin: Mutex::new(None),
                grant: Mutex::new(CapabilityGrant {
                    capabilities,
                    downgrades,
                }),
                sdr_format: Mutex::new(None),
                #[cfg(target_os = "linux")]
                dmabuf_modifiers: Mutex::new(HashMap::new()),
                state: Mutex::new(DomainState::Empty),
                ready: Condvar::new(),
                resources: Mutex::new(ResourceCache::new(memory_budget)),
                loader: OnceLock::new(),
                generation: AtomicU64::new(0),
                lost_generation: AtomicU64::new(0),
                lost_details: Mutex::new(None),
                clock: Mutex::new(DomainClock::default()),
                rate_listeners: Mutex::new(Vec::new()),
                wake_listeners: Mutex::new(Vec::new()),
            }),
        }
    }

    /// A process-unique identifier useful for diagnostics and cache scoping.
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// The maximum ordered updates waiting in each worker channel. A host
    /// that has to buffer messages before its worker exists uses the same
    /// bound for its own queue.
    pub fn update_capacity(&self) -> usize {
        self.inner.options.update_capacity
    }

    /// The depth of every worker's target pool, in target slots: the value
    /// the pool is built with, also reported by `RenderStats::pool_slots`.
    /// A host uses it for a view's
    /// [`FrameOutlet`](nsh_render_core::FrameOutlet) credits, so a pushing
    /// source's backpressure matches the pool it draws into.
    pub fn pool_slots(&self) -> usize {
        self.inner.options.slots
    }

    /// Starts a scene that shares this domain's device and resource cache.
    /// The worker presents the scene's frames through `outlet`.
    pub fn spawn<S: WgpuScene>(
        &self,
        scene: S,
        outlet: FrameOutlet,
        event_sink: EventSink,
    ) -> WgpuHandle {
        self.spawn_with_targets(scene, outlet, event_sink, None)
    }

    /// Starts a scene like [`Self::spawn`], rendering into the host's own
    /// target pool when `targets` is `Some`.
    ///
    /// Stage 2: the worker acquires the host's slots, imports their
    /// platform handles once per slot and submits each target back when the
    /// GPU finishes it. `None` keeps the stage 1 model, where the worker
    /// owns its presentation pool.
    pub fn spawn_with_targets<S: WgpuScene>(
        &self,
        scene: S,
        outlet: FrameOutlet,
        event_sink: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> WgpuHandle {
        crate::spawn_with_targets(self.clone(), scene, outlet, event_sink, targets)
    }

    /// What this domain's workers can deliver for a view on this platform,
    /// as the renderer interface declares it: the platform's standard
    /// declaration (its zero-copy path preferred, CPU readback always
    /// available), adjusted to the granted target format and color space.
    /// The representation a frame actually took stays
    /// live in `RenderStats.present_mode`.
    pub fn frame_capabilities(&self) -> SourceCapabilities {
        let granted = self.capabilities();
        platform_capabilities()
            .with_format(match granted.format {
                wgpu::TextureFormat::Bgra8Unorm => FrameFormat::Bgra8,
                wgpu::TextureFormat::Rgba16Float => FrameFormat::Rgba16Float,
                _ => FrameFormat::Rgba8,
            })
            .with_color_space(granted.color_space)
            .with_alpha(granted.alpha)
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

    pub(crate) fn options(&self) -> &WgpuOptions {
        &self.inner.options
    }

    /// Resolves the target capabilities from `support` and this worker's
    /// preferred SDR format, falling back to the domain's hint.
    fn resolve_capabilities_with(
        &self,
        support: capabilities::TargetSupport,
        preferred_sdr: Option<FrameFormat>,
    ) -> (TargetCapabilities, Vec<&'static str>) {
        let preferred_sdr = preferred_sdr.or_else(|| *lock(&self.inner.sdr_format));
        capabilities::resolve(
            self.inner.options.target,
            self.inner.options.max_side,
            support,
            preferred_sdr,
        )
    }

    /// Hints the preferred SDR target format. A device already created
    /// re-resolves its grant against the adapter's real formats; the next
    /// worker `establish` observes the new format. Non-SDR formats are
    /// ignored so a host target cannot clobber the SDR preference.
    ///
    /// Lock order is `state -> sdr_format -> grant` everywhere, matching
    /// `acquire`.
    pub fn prefer_target_format(&self, format: FrameFormat) {
        if !matches!(format, FrameFormat::Rgba8 | FrameFormat::Bgra8) {
            return;
        }
        let state = lock(&self.inner.state);
        let mut sdr_format = lock(&self.inner.sdr_format);
        *sdr_format = Some(format);
        let resolved = match &*state {
            DomainState::Ready(shared) => Some(capabilities::resolve(
                self.inner.options.target,
                self.inner.options.max_side,
                shared.support,
                Some(format),
            )),
            _ => None,
        };
        if let Some((capabilities, downgrades)) = resolved {
            *lock(&self.inner.grant) = CapabilityGrant {
                capabilities,
                downgrades,
            };
        }
    }

    /// Hints the DRM format modifiers the Linux display advertises for
    /// DMA-BUF import, in preference order. Each format keeps its own list.
    #[cfg(target_os = "linux")]
    pub fn prefer_dmabuf_modifiers(&self, format: FrameFormat, modifiers: &[u64]) {
        lock(&self.inner.dmabuf_modifiers).insert(format, modifiers.to_vec());
    }

    /// The display-advertised modifiers stored for `format`, or an empty
    /// slice when none were supplied for it.
    #[cfg(target_os = "linux")]
    pub(crate) fn dmabuf_modifiers_for(&self, format: FrameFormat) -> Vec<u64> {
        lock(&self.inner.dmabuf_modifiers)
            .get(&format)
            .cloned()
            .unwrap_or_default()
    }

    /// The generation of the domain's current device (0 before the first).
    ///
    /// The generation names the shared device the domain's workers render
    /// on: it advances only when a new device is created, never when one
    /// worker rebuilds its presentation pool or switches formats on the
    /// existing device. It is exposed for diagnostics and integration
    /// tests that assert a worker-local recovery did not destroy the
    /// device its siblings share.
    pub fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// The final-target capabilities this domain grants for
    /// `WgpuOptions::target`. Before the first device the answer is the
    /// platform's declaration; once an adapter exists it is the adapter's
    /// real answer.
    pub fn capabilities(&self) -> TargetCapabilities {
        lock(&self.inner.grant).capabilities
    }

    /// Why each requested target capability was downgraded (empty: the
    /// preference was granted in full), in the stable order
    /// `capabilities::resolve` reports them.
    pub fn target_downgrades(&self) -> Vec<&'static str> {
        lock(&self.inner.grant).downgrades.clone()
    }

    /// The final target format: the granted capabilities' format, the
    /// platform's SDR presentation format or its HDR half-float target.
    pub fn target_format(&self) -> wgpu::TextureFormat {
        lock(&self.inner.grant).capabilities.format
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
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn acquire(
        &self,
        previous_generation: u64,
        event_sink: EventSink,
    ) -> Result<WgpuContext, RenderError> {
        self.acquire_preferred(previous_generation, event_sink, None)
    }

    /// Acquires a context like [`Self::acquire`], resolving this worker's
    /// capabilities with `preferred_sdr` when one is given.
    pub(crate) fn acquire_preferred(
        &self,
        previous_generation: u64,
        event_sink: EventSink,
        preferred_sdr: Option<FrameFormat>,
    ) -> Result<WgpuContext, RenderError> {
        let mut state = lock(&self.inner.state);
        loop {
            match &*state {
                DomainState::Ready(shared) => {
                    // Never hand out a device known to be lost.
                    if shared.generation > previous_generation
                        && !self.device_lost_since(shared.generation)
                    {
                        let (capabilities, downgrades) =
                            self.resolve_capabilities_with(shared.support, preferred_sdr);
                        return Ok(self.context_for(shared, event_sink, capabilities, downgrades));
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
        let created = adapter::create_device(self.options(), pin);
        let mut state = lock(&self.inner.state);
        match created {
            Ok(mut shared) => {
                // The adapter exists now: resolve the preference against
                // what it can really render. The worker reports any gap as
                // one `targetChanged` after this first establish.
                let (capabilities, downgrades) =
                    self.resolve_capabilities_with(shared.support, preferred_sdr);
                *lock(&self.inner.grant) = CapabilityGrant {
                    capabilities,
                    downgrades: downgrades.clone(),
                };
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
                lock(&self.inner.resources).retain_generation(generation);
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
                Ok(self.context_for(&shared, event_sink, capabilities, downgrades))
            }
            Err(error) => {
                *state = DomainState::Failed(error.clone());
                self.inner.ready.notify_all();
                Err(error)
            }
        }
    }

    /// Returns a context on the current healthy shared device without
    /// replacing it, resolved with this worker's preferred SDR format. When
    /// the device is lost or missing, falls back to [`Self::acquire_preferred`].
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn reacquire_shared(
        &self,
        previous_generation: u64,
        event_sink: EventSink,
        preferred_sdr: Option<FrameFormat>,
    ) -> Result<WgpuContext, RenderError> {
        {
            let state = lock(&self.inner.state);
            if let DomainState::Ready(shared) = &*state
                && !self.device_lost_since(shared.generation)
            {
                let (capabilities, downgrades) =
                    self.resolve_capabilities_with(shared.support, preferred_sdr);
                return Ok(self.context_for(shared, event_sink, capabilities, downgrades));
            }
        }
        self.acquire_preferred(previous_generation, event_sink, preferred_sdr)
    }

    fn context_for(
        &self,
        shared: &SharedDevice,
        event_sink: EventSink,
        granted: TargetCapabilities,
        downgrades: Vec<&'static str>,
    ) -> WgpuContext {
        WgpuContext {
            device: shared.device.clone(),
            queue: shared.queue.clone(),
            adapter: shared.adapter.clone(),
            adapter_luid: shared.adapter_luid,
            generation: shared.generation,
            #[cfg(target_os = "linux")]
            submit_lock: shared.submit_lock.clone(),
            granted,
            downgrades,
            domain: self.clone(),
            event_sink,
            scale_factor: Arc::new(std::sync::atomic::AtomicU32::new(1.0_f32.to_bits())),
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }
}

/// The standard capability declaration of this platform's workers: the
/// zero-copy path where one exists, CPU readback always.
fn platform_capabilities() -> SourceCapabilities {
    #[cfg(target_vendor = "apple")]
    {
        SourceCapabilities::iosurface()
    }
    #[cfg(target_os = "windows")]
    {
        SourceCapabilities::shared_texture()
    }
    #[cfg(target_os = "linux")]
    {
        SourceCapabilities::dma_buf()
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "windows", target_os = "linux")))]
    {
        SourceCapabilities::readback()
    }
}
