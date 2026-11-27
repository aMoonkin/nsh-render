//! The shared device domain: identity, state and lifecycle.

use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use nsh_render_core::{FrameFormat, FrameKinds, PresentMode, RenderError, SourceCapabilities};

use crate::capabilities::{self, TargetCapabilities};
use crate::clock::{DomainClock, FrameRateListener};
use crate::device::adapter::{self, AdapterLuid};
use crate::device::cache::ResourceCache;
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
    /// The final-target capabilities granted for `options.target`, resolved
    /// once at creation.
    pub(crate) capabilities: TargetCapabilities,
    /// Why each requested target capability was downgraded, in the stable
    /// order `capabilities::resolve` reports them.
    pub(crate) downgrades: Vec<&'static str>,
    pub(crate) state: Mutex<DomainState>,
    pub(crate) ready: Condvar,
    pub(crate) resources: Mutex<ResourceCache>,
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
    pub(crate) generation: u64,
}

impl WgpuDeviceDomain {
    /// Creates a lazy domain. No GPU work happens on the calling thread.
    pub fn new(options: WgpuOptions) -> Self {
        static NEXT_ID: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
        let id = NEXT_ID
            .get_or_init(|| std::sync::atomic::AtomicU64::new(1))
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (capabilities, downgrades) = capabilities::resolve(
            options.target,
            options.max_side,
            capabilities::platform_format(),
        );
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

    /// The maximum ordered updates waiting in each worker channel. A host
    /// that has to buffer messages before its worker exists uses the same
    /// bound for its own queue.
    pub fn update_capacity(&self) -> usize {
        self.inner.options.update_capacity
    }

    /// Starts a scene that shares this domain's device and resource cache.
    /// The worker presents the scene's frames through `outlet`.
    pub fn spawn<S: WgpuScene>(
        &self,
        scene: S,
        outlet: FrameOutlet,
        event_sink: EventSink,
    ) -> WgpuHandle {
        crate::spawn(self.clone(), scene, outlet, event_sink)
    }

    /// What this domain's workers can deliver for a view on this platform,
    /// as the frame-source interface declares it: the platform's zero-copy path
    /// preferred, CPU readback always available, the granted target format
    /// and color space. The representation a frame actually took stays
    /// live in `RenderStats.present_mode`.
    pub fn frame_capabilities(&self) -> SourceCapabilities {
        let granted = self.capabilities();
        let format = match granted.format {
            wgpu::TextureFormat::Bgra8Unorm => FrameFormat::Bgra8,
            _ => FrameFormat::Rgba8,
        };
        SourceCapabilities::new(
            platform_kinds(),
            platform_preferred(),
            format,
            granted.color_space,
        )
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

    /// The generation of the domain's current device (0 before the first).
    pub(crate) fn current_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// The final-target capabilities this domain grants, resolved once from
    /// `WgpuOptions::target` at creation.
    pub fn capabilities(&self) -> TargetCapabilities {
        self.inner.capabilities
    }

    /// Why each requested target capability was downgraded (empty: the
    /// preference was granted in full), in the stable order
    /// `capabilities::resolve` reports them.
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
        let created = adapter::create_device(self.options(), pin);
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
            scale_factor: Arc::new(std::sync::atomic::AtomicU32::new(1.0_f32.to_bits())),
        }
    }
}

/// The frame representations this platform's workers may deliver: the
/// zero-copy path when one exists, CPU readback always.
fn platform_kinds() -> FrameKinds {
    #[cfg(target_vendor = "apple")]
    {
        FrameKinds::IOSURFACE.union(FrameKinds::READBACK)
    }
    #[cfg(target_os = "windows")]
    {
        FrameKinds::SHARED_TEXTURE.union(FrameKinds::READBACK)
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
    {
        FrameKinds::READBACK
    }
}

/// The representation this platform's workers prefer.
fn platform_preferred() -> PresentMode {
    #[cfg(target_vendor = "apple")]
    {
        PresentMode::IoSurface
    }
    #[cfg(target_os = "windows")]
    {
        PresentMode::SharedTexture
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "windows")))]
    {
        PresentMode::Readback
    }
}
