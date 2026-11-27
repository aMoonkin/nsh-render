//! The scene-driven runtime above the frame-source seam.
//!
//! [`crate::FrameSource`] is the display half of the contract: anything that
//! can produce frames for a view. This module is the layer above it — a
//! [`Runtime`] is a renderer of its own: it owns a device domain, spawns one
//! worker per view and consumes the scene vocabulary (updates, input,
//! picking) a bare frame source never sees. A platform host drives a
//! [`FrameSource`], never a `Runtime` directly; [`crate::RuntimeSource`]
//! adapts any `Runtime` and its scene factory into one.
//!
//! A runtime spawns one [`ViewHandle`] per view, ticks the runtime's shared
//! clock and hands every frame to the application-provided sinks. The scene
//! type is opaque here — the platform never calls into it.

use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::{FrameOutlet, PhysicalSize, RenderError, RenderStats, RenderUpdate};

#[cfg(target_os = "windows")]
use crate::AdapterLuid;

/// A thread-safe destination for render events.
pub type EventSink = Arc<dyn Fn(RenderEvent) + Send + Sync + 'static>;

/// A thread-safe destination for a scene's business updates and input.
///
/// This is the scene layer's channel: a bare frame source has no use for it
/// and its [`crate::AttachedView::updates`] is `None`.
pub type UpdateSink = Arc<dyn Fn(RenderUpdate) + Send + Sync + 'static>;

/// The bound a bare frame source reports for [`FrameSource::update_capacity`]
/// — the same default the backends' workers use.
///
/// [`FrameSource::update_capacity`]: crate::FrameSource::update_capacity
pub const DEFAULT_UPDATE_CAPACITY: usize = 4096;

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
    /// Counters, presenter facts and the last completed diagnostic
    /// second's timings, after a submitted or displayed frame.
    Stats(RenderStats),
}

/// The renderer a platform host drives. One runtime owns the domain; every
/// view gets a handle.
pub trait Runtime: Clone + Send + Sync + 'static {
    /// The application's scene. The host never calls into it: it is opaque
    /// to the platform.
    type Scene: 'static;

    /// One view's worker.
    type Handle: ViewHandle;

    /// Starts a scene that shares this runtime's domain. The outlet is the
    /// view's end of the frame-source seam: the worker presents through it.
    fn spawn(&self, scene: Self::Scene, outlet: FrameOutlet, events: EventSink) -> Self::Handle;

    /// A process-unique identifier useful for diagnostics and cache scoping.
    fn id(&self) -> u64;

    /// One display callback from the platform's clock, in seconds on the
    /// platform's monotonic clock, with this vsync's period in seconds.
    fn tick(&self, now: f64, interval: f64);

    /// The maximum ordered updates waiting in each worker channel.
    fn update_capacity(&self) -> usize;

    /// The highest frame-rate cap among the runtime's visible viewports
    /// (`None`: one is uncapped, so the platform's clock runs at the
    /// display's rate).
    fn max_frame_rate(&self) -> Option<u32>;

    /// Registers `listener` for changes to [`Self::max_frame_rate`];
    /// returns its id for [`Self::remove_frame_rate_listener`].
    fn add_frame_rate_listener(&self, listener: Arc<dyn Fn() + Send + Sync>) -> u64;

    /// Removes the frame-rate listener with `id`.
    fn remove_frame_rate_listener(&self, id: u64);

    /// Destroys the runtime's current device (a diagnostic): the next
    /// worker turn notices the loss and recovers.
    fn force_device_lost(&self) -> bool;

    /// Pins the runtime's device to the host window's adapter; returns the
    /// LUID the runtime will actually use.
    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid;
}

/// One view's worker.
pub trait ViewHandle: Clone + Send + Sync + 'static {
    /// Queues a business update.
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
    /// logical input point covers.
    fn set_scale_factor(&self, scale: f32);

    /// Changes the physical target size.
    fn resize(&self, size: PhysicalSize);

    /// Requests worker shutdown without joining it on the caller's thread.
    fn shutdown(&self);
}
