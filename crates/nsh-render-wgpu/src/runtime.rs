//! The backend's implementation of the platform interface: a typed runtime over
//! one device domain, and the worker handle as a contract [`ViewHandle`].

use std::{marker::PhantomData, sync::Arc};

use nsh_render_core::{EventSink, FrameFormat, FrameOutlet, PhysicalSize, RenderUpdate, Targets};
use nsh_render_runtime::{Runtime, ViewHandle};

use crate::{WgpuDeviceDomain, WgpuHandle, WgpuScene};

#[cfg(target_os = "windows")]
use nsh_render_core::AdapterLuid;

/// A wgpu device domain with its scene type fixed, handable to a platform
/// host through [`Runtime`].
///
/// The domain itself does not name the scene its workers run; this wrapper
/// pairs the two so a generic platform crate can spawn views without seeing
/// wgpu types.
pub struct WgpuRuntime<S> {
    domain: WgpuDeviceDomain,
    /// The scene type only names what [`Runtime::spawn`] accepts; it is not
    /// stored, so the runtime stays `Send + Sync` for every scene.
    scene: PhantomData<fn() -> S>,
}

impl<S> Clone for WgpuRuntime<S> {
    fn clone(&self) -> Self {
        Self {
            domain: self.domain.clone(),
            scene: PhantomData,
        }
    }
}

impl<S: WgpuScene> WgpuRuntime<S> {
    /// Wraps a device domain as the runtime for scene `S`.
    pub fn new(domain: WgpuDeviceDomain) -> Self {
        Self {
            domain,
            scene: PhantomData,
        }
    }
}

impl<S: WgpuScene> Runtime for WgpuRuntime<S> {
    type Content = S;
    type Handle = WgpuHandle;

    fn spawn(&self, scene: S, outlet: FrameOutlet, events: EventSink) -> WgpuHandle {
        self.domain.spawn(scene, outlet, events)
    }

    fn spawn_with_targets(
        &self,
        scene: S,
        outlet: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> WgpuHandle {
        self.domain
            .spawn_with_targets(scene, outlet, events, targets)
    }

    fn id(&self) -> u64 {
        self.domain.id()
    }

    fn tick(&self, now: f64, interval: f64) {
        self.domain.tick(now, interval);
    }

    fn update_capacity(&self) -> usize {
        self.domain.update_capacity()
    }

    fn pool_slots(&self) -> usize {
        self.domain.pool_slots()
    }

    fn max_frame_rate(&self) -> Option<u32> {
        self.domain.max_frame_rate()
    }

    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.domain.add_frame_rate_listener(listener)
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        self.domain.remove_frame_rate_listener(id);
    }

    fn needs_tick(&self) -> bool {
        self.domain.needs_tick()
    }

    fn add_wake_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.domain.add_wake_listener(listener)
    }

    fn remove_wake_listener(&self, id: u64) {
        self.domain.remove_wake_listener(id);
    }

    fn reports_frame_stats(&self) -> bool {
        // Every worker emits one authoritative snapshot per presented
        // frame; the platform presenter must not add a second.
        true
    }

    fn force_device_lost(&self) -> bool {
        self.domain.force_device_lost()
    }

    fn prefer_target_format(&self, format: FrameFormat) {
        self.domain.prefer_target_format(format);
    }

    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: FrameFormat, modifiers: &[u64]) {
        self.domain.prefer_dmabuf_modifiers(format, modifiers);
    }

    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        self.domain.pin_adapter(luid)
    }
}

impl ViewHandle for WgpuHandle {
    fn update(&self, update: RenderUpdate) {
        WgpuHandle::update(self, update);
    }

    fn set_visible(&self, visible: bool) {
        WgpuHandle::set_visible(self, visible);
    }

    fn set_continuous(&self, continuous: bool) {
        WgpuHandle::set_continuous(self, continuous);
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        WgpuHandle::set_frame_rate(self, rate);
    }

    fn set_scale_factor(&self, scale: f32) {
        WgpuHandle::set_scale_factor(self, scale);
    }

    fn set_render_scale(&self, scale: f32) {
        WgpuHandle::set_render_scale(self, scale);
    }

    fn resize(&self, size: PhysicalSize) {
        WgpuHandle::resize(self, size);
    }

    fn reset(&self) {
        WgpuHandle::reset(self);
    }

    fn recover(&self) {
        WgpuHandle::recover(self);
    }

    fn request_frame(&self) {
        WgpuHandle::request_frame(self);
    }

    fn shutdown(&self) {
        WgpuHandle::shutdown(self);
    }

    fn dmabuf_unsupported(&self) {
        WgpuHandle::dmabuf_unsupported(self);
    }

    fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
        WgpuHandle::fallback_dmabuf_format(self, alternate)
    }
}
