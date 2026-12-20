//! The content-driven runtime above the renderer interface.
//!
//! `nsh-render-core`'s [`Renderer`](nsh_render_core::Renderer) is the
//! display half of the contract: anything that can produce frames for a
//! view. This module is the layer above it — a [`Runtime`] is a renderer of
//! its own: it owns a device domain, spawns one worker per view and
//! consumes the ordered updates and input a bare renderer never sees. A
//! platform host drives a `Renderer`, never a `Runtime` directly;
//! [`crate::RuntimeSource`] adapts any `Runtime` and its content factory
//! into one.
//!
//! A runtime spawns one [`ViewHandle`] per view, ticks the runtime's shared
//! clock and hands every frame to the application-provided sinks. The
//! content type is opaque here — the platform never calls into it.

use std::sync::Arc;

use nsh_render_core::{
    EventSink, FrameFormat, FrameOutlet, PhysicalSize, RenderUpdate, TARGET_SLOTS, Targets,
};

#[cfg(target_os = "windows")]
use nsh_render_core::AdapterLuid;

/// The renderer a platform host drives. One runtime owns the domain; every
/// view gets a handle.
pub trait Runtime: Clone + Send + Sync + 'static {
    /// The content the runtime renders. The host never calls into it: it is
    /// opaque to the platform.
    type Content: 'static;

    /// One view's worker.
    type Handle: ViewHandle;

    /// Starts a content instance that shares this runtime's domain. The
    /// outlet is the view's end of the renderer interface: the worker
    /// presents through it.
    fn spawn(&self, content: Self::Content, outlet: FrameOutlet, events: EventSink)
    -> Self::Handle;

    /// Starts a content instance like [`Self::spawn`], rendering into the
    /// host's own target pool when `targets` is `Some`.
    ///
    /// Stage 2: a source attached to a host-owned pool acquires the host's
    /// slots and submits them back instead of presenting through `outlet`.
    /// The default ignores `targets` and spawns the stage 1 worker, which is
    /// the right fallback for a runtime with no host-target path.
    fn spawn_with_targets(
        &self,
        content: Self::Content,
        outlet: FrameOutlet,
        events: EventSink,
        targets: Option<Arc<dyn Targets>>,
    ) -> Self::Handle {
        let _ = targets;
        self.spawn(content, outlet, events)
    }

    /// A process-unique identifier useful for diagnostics and cache scoping.
    fn id(&self) -> u64;

    /// One display callback from the platform's clock, in seconds on the
    /// platform's monotonic clock, with this vsync's period in seconds.
    fn tick(&self, now: f64, interval: f64);

    /// The maximum ordered updates waiting in each worker channel.
    fn update_capacity(&self) -> usize;

    /// The depth of the target pool the runtime's workers draw into, in
    /// target slots. A host uses it for the view's
    /// [`FrameOutlet`](nsh_render_core::FrameOutlet) credits, so a pushing
    /// source's backpressure matches the pool it draws into. The default is
    /// the contract's [`TARGET_SLOTS`].
    fn pool_slots(&self) -> usize {
        TARGET_SLOTS
    }

    /// The highest frame-rate cap among the runtime's visible viewports
    /// (`None`: one is uncapped, so the platform's clock runs at the
    /// display's rate).
    fn max_frame_rate(&self) -> Option<u32>;

    /// Registers `listener` for changes to [`Self::max_frame_rate`];
    /// returns its id for [`Self::remove_frame_rate_listener`].
    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64;

    /// Removes the frame-rate listener with `id`.
    fn remove_frame_rate_listener(&self, id: u64);

    /// Whether a clock tick would produce work for any of the runtime's
    /// views. A clean driven runtime answers `false`, so the platform's
    /// clock may stop until a wake listener fires. The default is `true`:
    /// a runtime with no demand tracking keeps its platform clock running.
    fn needs_tick(&self) -> bool {
        true
    }

    /// Registers `listener` for demand changes; returns its id for
    /// [`Self::remove_wake_listener`]. The default never registers.
    fn add_wake_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let _ = listener;
        0
    }

    /// Removes the wake listener with `id`.
    fn remove_wake_listener(&self, id: u64) {
        let _ = id;
    }

    /// Whether this runtime's workers emit the authoritative per-frame
    /// statistics themselves. The default is `false`: the platform
    /// presenter reports for a runtime that does not.
    fn reports_frame_stats(&self) -> bool {
        false
    }

    /// Destroys the runtime's current device (a diagnostic): the next
    /// worker turn notices the loss and recovers.
    fn force_device_lost(&self) -> bool;

    /// Hints the preferred SDR target format the platform presenter can
    /// import zero-copy. The default is a no-op.
    fn prefer_target_format(&self, format: FrameFormat) {
        let _ = format;
    }

    /// Hints the DRM format modifiers the Linux presenter's display advertises
    /// for DMA-BUF import (in preference order). The default is a no-op.
    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: FrameFormat, modifiers: &[u64]) {
        let _ = (format, modifiers);
    }

    /// Pins the runtime's device to the host window's adapter; returns the
    /// LUID the runtime will actually use.
    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid;
}

/// One view's worker.
pub trait ViewHandle: Clone + Send + Sync + 'static {
    /// Queues an ordered update.
    fn update(&self, update: RenderUpdate);

    /// Reports whether the viewport is visible. While it is not, the
    /// runtime sends the worker no ticks.
    fn set_visible(&self, visible: bool);

    /// Enables or disables continuous rendering.
    fn set_continuous(&self, continuous: bool);

    /// Sets the viewport's frame-rate cap in frames per second (`None`:
    /// the runtime-level fallback).
    fn set_frame_rate(&self, rate: Option<u32>);

    /// Sets the viewport's scale factor: how many physical texels one
    /// logical input point covers. The host passes the *effective* factor
    /// (`display_scale × render_scale`).
    fn set_scale_factor(&self, scale: f32);

    /// Sets the viewport's render scale alone, for statistics (`1.0`:
    /// native resolution). The effective scale factor already folds it in;
    /// the default keeps a runtime that does not track it.
    fn set_render_scale(&self, scale: f32) {
        let _ = scale;
    }

    /// Changes the physical target size.
    fn resize(&self, size: PhysicalSize);

    /// Drops pending updates and asks the content to forget derived state
    /// (`reset`). A control signal, not an ordered update: it must never
    /// block the caller, even when the worker's channel is full. The default
    /// does nothing.
    fn reset(&self) {}

    /// Asks the content to rebuild whatever it derives from its device
    /// (`recover`). The default does nothing.
    fn recover(&self) {}

    /// Asks for one frame (`capture`): mark the view dirty and wake its
    /// worker, without resetting state or rebuilding its device. The
    /// default does nothing.
    fn request_frame(&self) {}

    /// Requests worker shutdown without joining it on the caller's thread.
    fn shutdown(&self);

    /// Reports that the host's presenter could not import a DMA-BUF frame:
    /// a source with a CPU-readback fallback switches to it for this view.
    /// The default ignores the signal.
    fn dmabuf_unsupported(&self) {}

    /// Reports that the presenter could not import a DMA-BUF of its current
    /// format and asks the source to switch to `alternate` before giving up
    /// on DMA-BUF. Returns `true` when the source accepted the switch.
    fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
        let _ = alternate;
        false
    }
}
