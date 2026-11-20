use std::{
    any::Any,
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_render::RenderError;
use serde_json::Value as JsonValue;

use crate::{EventSink, FrameSink, RenderEvent, WgpuHandle, WgpuScene, wgpu};

/// Configuration shared by all scenes in one device domain.
#[derive(Debug, Clone)]
pub struct WgpuOptions {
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
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            power_preference: wgpu::PowerPreference::HighPerformance,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            allow_software_adapter: false,
            max_side: 8192,
            update_capacity: 4096,
            recovery: RecoveryOptions::default(),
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

struct DomainInner {
    id: u64,
    options: WgpuOptions,
    state: Mutex<DomainState>,
    ready: Condvar,
    resources: Mutex<ResourceCache>,
    /// Bumped on every successful device creation; the first device is 1.
    generation: AtomicU64,
    /// The highest generation whose device reported itself lost (0: none).
    lost_generation: AtomicU64,
    lost_details: Mutex<Option<LostNotice>>,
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
    generation: u64,
}

impl WgpuDeviceDomain {
    /// Creates a lazy domain. No GPU work happens on the calling thread.
    pub fn new(options: WgpuOptions) -> Self {
        static NEXT_ID: OnceLock<std::sync::atomic::AtomicU64> = OnceLock::new();
        let id = NEXT_ID
            .get_or_init(|| std::sync::atomic::AtomicU64::new(1))
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Self {
            inner: Arc::new(DomainInner {
                id,
                options,
                state: Mutex::new(DomainState::Empty),
                ready: Condvar::new(),
                resources: Mutex::new(HashMap::new()),
                generation: AtomicU64::new(0),
                lost_generation: AtomicU64::new(0),
                lost_details: Mutex::new(None),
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

    /// The final target format for this platform's preferred presentation.
    pub fn target_format(&self) -> wgpu::TextureFormat {
        #[cfg(target_vendor = "apple")]
        {
            wgpu::TextureFormat::Bgra8Unorm
        }
        #[cfg(not(target_vendor = "apple"))]
        {
            wgpu::TextureFormat::Rgba8Unorm
        }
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

        let created = create_device(self.options());
        let mut state = lock(&self.inner.state);
        match created {
            Ok(mut shared) => {
                let generation = self.inner.generation.fetch_add(1, Ordering::AcqRel) + 1;
                shared.generation = generation;
                // wgpu fires this callback from `Device::poll` once the
                // device is lost; the workers poll it every frame and pick
                // the notice up, so detection never blocks a worker.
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
                        }
                    });
                // Entries from older generations belong to dead devices.
                lock(&self.inner.resources).retain(|_, (cached, _)| *cached == generation);
                *state = DomainState::Ready(shared.clone());
                self.inner.ready.notify_all();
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
            generation: shared.generation,
            domain: self.clone(),
            event_sink,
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
    /// The device generation this context belongs to. It starts at 1 and is
    /// bumped on every device restart; contexts, target pools and frames of
    /// an older generation are stale and must be rebuilt or dropped.
    pub generation: u64,
    domain: WgpuDeviceDomain,
    event_sink: EventSink,
}

impl WgpuContext {
    /// The shared domain identifier.
    pub fn domain_id(&self) -> u64 {
        self.domain.id()
    }

    /// The final target format for this platform's preferred presentation.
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

fn create_device(options: &WgpuOptions) -> Result<SharedDevice, RenderError> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: options.power_preference,
        ..Default::default()
    }))
    .map_err(|error| RenderError::unavailable(format!("no wgpu adapter: {error}")))?;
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
    Ok(SharedDevice {
        device: Arc::new(device),
        queue: Arc::new(queue),
        adapter: adapter.get_info(),
        // Assigned by `acquire`, which owns generation accounting.
        generation: 0,
    })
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
