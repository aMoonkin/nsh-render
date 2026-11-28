//! The messages a worker's channel carries.

use nsh_render_core::RenderUpdate;
use std::time::Instant;

/// What a worker's channel carries. `Tick` and `Wake` are the clock's and
/// the control plane's; `Update` and `Reset` are the application's. The
/// viewport state (visible, continuous, frame rate, size, scale) is not a
/// message: it lives in [`crate::control::ViewportControl`], which the
/// worker and the clock read directly.
#[derive(Debug)]
pub(crate) enum WorkerMessage {
    Update(RenderUpdate),
    /// One vsync of the domain's logical clock: the platform clock's
    /// timestamp and the vsync's period, both in seconds, and when the
    /// domain queued the tick (the pacing log's latency base).
    Tick {
        now: f64,
        interval: f64,
        queued_at: Instant,
    },
    /// Wakes a blocked worker without a tick (a lost or replaced device, or
    /// a shutdown flag that was just set).
    Wake,
    /// The application dropped its state or asked to start over: pending
    /// updates are stale by definition. Sent with a blocking send so it can
    /// never be dropped, and therefore ordered with the updates around it.
    Reset,
}
