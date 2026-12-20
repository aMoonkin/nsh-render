//! The adapter from the hosting contract to the renderer interface: a
//! [`Runtime`] and its content factory, presented as a
//! [`Renderer`](nsh_render_core::Renderer).

use std::sync::Arc;

use nsh_render_core::{
    AttachedView, FrameClock, FrameFormat, PhysicalSize, RenderUpdate, Renderer,
    SourceCapabilities, SourceView, UpdateSink, ViewBinding,
};

#[cfg(target_os = "windows")]
use nsh_render_core::AdapterLuid;

use crate::{Runtime, ViewHandle};

/// A content-driven [`Runtime`] paired with its content factory, expressed
/// as a [`Renderer`].
///
/// This is the bridge every content-driven backend crosses, so the platform
/// hosts see exactly one interface: `attach` spawns the runtime's worker for the
/// view, the worker presents through the binding's outlet, and the
/// runtime's clock, caps and diagnostics answer the `Renderer` queries.
/// A content-driven runtime is always [`FrameClock::Driven`].
pub struct RuntimeSource<R: Runtime, F> {
    runtime: R,
    make_content: F,
    capabilities: SourceCapabilities,
}

impl<R: Runtime, F> RuntimeSource<R, F> {
    /// Pairs `runtime` with the content factory its views are spawned from
    /// and the capabilities the backend can deliver on this platform.
    pub fn new(runtime: R, capabilities: SourceCapabilities, make_content: F) -> Self {
        Self {
            runtime,
            make_content,
            capabilities,
        }
    }

    /// The adapted runtime.
    pub fn runtime(&self) -> &R {
        &self.runtime
    }
}

impl<R, F> Renderer for RuntimeSource<R, F>
where
    R: Runtime,
    F: Fn() -> R::Content + Send + Sync + 'static,
{
    fn capabilities(&self) -> SourceCapabilities {
        self.capabilities
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Driven
    }

    fn attach(&self, view: ViewBinding) -> AttachedView {
        let ViewBinding {
            outlet,
            events,
            size,
            scale,
            // Stage 2: the runtime renders into the host's pool when the
            // binding carries one, and keeps its own pool otherwise.
            targets,
        } = view;
        // A Windows host pins the source before it attaches; a binding that
        // somehow carries a pool without that pin still names the adapter a
        // shared texture can cross, so pin defensively here.
        #[cfg(target_os = "windows")]
        if let Some(luid) = targets.as_ref().and_then(|targets| targets.adapter_luid()) {
            let _ = self.runtime.pin_adapter(luid);
        }
        let handle =
            self.runtime
                .spawn_with_targets((self.make_content)(), outlet, events, targets);
        handle.resize(size);
        handle.set_scale_factor(scale);
        let updates: UpdateSink = {
            let handle = handle.clone();
            Arc::new(move |update: RenderUpdate| handle.update(update))
        };
        AttachedView {
            view: Arc::new(RuntimeView(handle)),
            updates: Some(updates),
        }
    }

    fn outlet_credits(&self) -> usize {
        self.runtime.pool_slots()
    }

    fn id(&self) -> u64 {
        self.runtime.id()
    }

    fn tick(&self, now: f64, interval: f64) {
        self.runtime.tick(now, interval);
    }

    fn max_frame_rate(&self) -> Option<u32> {
        self.runtime.max_frame_rate()
    }

    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.runtime.add_frame_rate_listener(listener)
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        self.runtime.remove_frame_rate_listener(id)
    }

    fn needs_tick(&self) -> bool {
        self.runtime.needs_tick()
    }

    fn add_wake_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        self.runtime.add_wake_listener(listener)
    }

    fn remove_wake_listener(&self, id: u64) {
        self.runtime.remove_wake_listener(id)
    }

    fn reports_frame_stats(&self) -> bool {
        self.runtime.reports_frame_stats()
    }

    fn update_capacity(&self) -> usize {
        self.runtime.update_capacity()
    }

    fn force_device_lost(&self) -> bool {
        self.runtime.force_device_lost()
    }

    fn prefer_target_format(&self, format: FrameFormat) {
        self.runtime.prefer_target_format(format);
    }

    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: FrameFormat, modifiers: &[u64]) {
        self.runtime.prefer_dmabuf_modifiers(format, modifiers);
    }

    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        self.runtime.pin_adapter(luid)
    }
}

/// The [`SourceView`] over one runtime view's handle.
struct RuntimeView<H>(H);

impl<H: ViewHandle> SourceView for RuntimeView<H> {
    fn set_visible(&self, visible: bool) {
        self.0.set_visible(visible);
    }

    fn set_continuous(&self, continuous: bool) {
        self.0.set_continuous(continuous);
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        self.0.set_frame_rate(rate);
    }

    fn set_scale_factor(&self, scale: f32) {
        self.0.set_scale_factor(scale);
    }

    fn set_render_scale(&self, scale: f32) {
        self.0.set_render_scale(scale);
    }

    fn resize(&self, size: PhysicalSize) {
        self.0.resize(size);
    }

    fn reset(&self) {
        self.0.reset();
    }

    fn recover(&self) {
        self.0.recover();
    }

    fn request_frame(&self) {
        self.0.request_frame();
    }

    fn shutdown(&self) {
        self.0.shutdown();
    }

    fn dmabuf_unsupported(&self) {
        self.0.dmabuf_unsupported();
    }

    fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
        self.0.fallback_dmabuf_format(alternate)
    }
}

#[cfg(test)]
mod tests;
