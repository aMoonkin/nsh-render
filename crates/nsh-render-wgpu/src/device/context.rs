//! The shared wgpu context a scene receives.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU32, Ordering},
};

use serde_json::Value as JsonValue;

use crate::capabilities::TargetCapabilities;
use crate::device::{AdapterLuid, WgpuDeviceDomain};
use crate::{EventSink, RenderEvent};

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
    pub(super) adapter_luid: Option<AdapterLuid>,
    /// The device generation this context belongs to. It starts at 1 and is
    /// bumped on every device restart; contexts, target pools and frames of
    /// an older generation are stale and must be rebuilt or dropped.
    pub generation: u64,
    /// Serialises queue submissions on Linux so a queued external signal
    /// semaphore cannot be stolen by a sibling worker's submission. Code
    /// that queues an external signal semaphore must hold this lock across
    /// `add_signal_semaphore` and `queue.submit`; Linux scenes submitting
    /// ordinary work use [`WgpuContext::submit_commands`] instead.
    #[cfg(target_os = "linux")]
    pub(crate) submit_lock: Arc<std::sync::Mutex<()>>,
    /// The final-target capabilities this context grants, snapshotted when
    /// the context was created so another viewport's preference change cannot
    /// mutate this worker's target format mid-generation.
    pub(super) granted: TargetCapabilities,
    /// Why each requested capability was downgraded for this context.
    pub(super) downgrades: Vec<&'static str>,
    pub(super) domain: WgpuDeviceDomain,
    pub(super) event_sink: EventSink,
    /// The viewport's logical-to-physical scale, as `f32` bits.
    pub(super) scale_factor: Arc<AtomicU32>,
    /// Set when the owning device generation is dropped: a background
    /// creation started from this context is discarded instead of cached.
    pub(super) cancelled: Arc<AtomicBool>,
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

    /// The final-target capabilities this context was established with.
    pub fn capabilities(&self) -> TargetCapabilities {
        self.granted
    }

    /// The final target format: the granted capabilities' format.
    pub fn target_format(&self) -> wgpu::TextureFormat {
        self.granted.format
    }

    /// The final target's granted sample count (1: no MSAA).
    pub fn sample_count(&self) -> u32 {
        self.granted.sample_count
    }

    /// Why each requested target capability was downgraded for this context.
    pub(crate) fn downgrades(&self) -> &[&'static str] {
        &self.downgrades
    }

    /// Submits `command_buffers` while holding the Linux queue submit lock,
    /// so a pending external signal semaphore cannot be stolen by another
    /// worker's submission.
    #[cfg(target_os = "linux")]
    pub fn submit_commands<I>(&self, command_buffers: I)
    where
        I: IntoIterator<Item = wgpu::CommandBuffer>,
    {
        let _guard = self
            .submit_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.queue.submit(command_buffers);
    }

    /// The display-advertised DRM format modifiers for `format`.
    #[cfg(target_os = "linux")]
    pub(crate) fn dmabuf_modifiers(&self, format: wgpu::TextureFormat) -> Vec<u64> {
        let frame_format = match format {
            wgpu::TextureFormat::Rgba8Unorm => nsh_render_core::FrameFormat::Rgba8,
            wgpu::TextureFormat::Bgra8Unorm => nsh_render_core::FrameFormat::Bgra8,
            _ => return Vec::new(),
        };
        self.domain.dmabuf_modifiers_for(frame_format)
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
}
