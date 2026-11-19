use std::{
    any::Any,
    collections::HashMap,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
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
        }
    }
}

/// One AppView's shared adapter, device, queue and typed resource cache.
///
/// Creation is lazy and runs on the first scene worker. Other scene workers
/// may wait for initialization; the platform UI thread never touches this
/// blocking path.
#[derive(Clone)]
pub struct WgpuDeviceDomain {
    inner: Arc<DomainInner>,
}

type ResourceKey = Arc<str>;
type SharedResource = Arc<dyn Any + Send + Sync>;
type ResourceCache = HashMap<ResourceKey, SharedResource>;

struct DomainInner {
    id: u64,
    options: WgpuOptions,
    state: Mutex<DomainState>,
    ready: Condvar,
    resources: Mutex<ResourceCache>,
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

    pub(crate) fn context(&self, event_sink: EventSink) -> Result<WgpuContext, RenderError> {
        let mut state = lock(&self.inner.state);
        loop {
            match &*state {
                DomainState::Ready(shared) => {
                    return Ok(WgpuContext {
                        device: shared.device.clone(),
                        queue: shared.queue.clone(),
                        adapter: shared.adapter.clone(),
                        generation: 1,
                        domain: self.clone(),
                        event_sink,
                    });
                }
                DomainState::Failed(error) => return Err(error.clone()),
                DomainState::Creating => {
                    state = self
                        .inner
                        .ready
                        .wait(state)
                        .unwrap_or_else(|e| e.into_inner());
                }
                DomainState::Empty => {
                    *state = DomainState::Creating;
                    break;
                }
            }
        }
        drop(state);

        let created = create_device(self.options());
        let mut state = lock(&self.inner.state);
        match created {
            Ok(shared) => {
                *state = DomainState::Ready(shared);
                self.inner.ready.notify_all();
                let DomainState::Ready(shared) = &*state else {
                    unreachable!()
                };
                Ok(WgpuContext {
                    device: shared.device.clone(),
                    queue: shared.queue.clone(),
                    adapter: shared.adapter.clone(),
                    generation: 1,
                    domain: self.clone(),
                    event_sink,
                })
            }
            Err(error) => {
                *state = DomainState::Failed(error.clone());
                self.inner.ready.notify_all();
                Err(error)
            }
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
    /// The current context generation.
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
    /// A key is the cache identity. Reusing it with a different Rust type is
    /// an error rather than a failed downcast or silent resource replacement.
    pub fn shared_resource<T: Any + Send + Sync>(
        &self,
        key: &'static str,
        create: impl FnOnce() -> Result<T, RenderError>,
    ) -> Result<Arc<T>, RenderError> {
        let cache_key = Arc::<str>::from(key);
        let mut resources = lock(&self.domain.inner.resources);
        if let Some(resource) = resources.get(&cache_key) {
            return resource.clone().downcast::<T>().map_err(|_| {
                RenderError::invalid(format!("shared resource `{key}` changed type"))
            });
        }
        // Scene workers may wait here while another scene creates a pipeline;
        // no platform UI thread holds or waits for this lock.
        let resource = Arc::new(create()?);
        resources.insert(cache_key, resource.clone());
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
    log::info!(
        "render device domain: backend={:?} adapter={} ({})",
        adapter.get_info().backend,
        adapter.get_info().name,
        adapter.get_info().device
    );
    Ok(SharedDevice {
        device: Arc::new(device),
        queue: Arc::new(queue),
        adapter: adapter.get_info(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink() -> EventSink {
        Arc::new(|_| {})
    }

    #[test]
    fn concurrent_scenes_share_device_queue_and_typed_resources() {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        });
        let mut workers = Vec::new();
        for _ in 0..4 {
            let domain = domain.clone();
            workers.push(std::thread::spawn(move || {
                let cx = domain.context(sink()).expect("a real test adapter");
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
}
