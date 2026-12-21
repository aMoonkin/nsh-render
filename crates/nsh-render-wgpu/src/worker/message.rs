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
    /// One business update, stamped with the control plane's reset epoch at
    /// the moment it was sent. The worker drops an update stamped before the
    /// reset it just applied, so a reset that could not enter a full channel
    /// still discards everything queued before it while keeping what the
    /// application sent after.
    Update { update: RenderUpdate, epoch: u64 },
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
    /// updates are stale by definition. Sent through the ordered update
    /// channel when it has room; a full channel routes it through the
    /// control plane's reset epoch instead.
    Reset,
    /// The Linux presenter could not import a DMA-BUF of the current format
    /// and asks the worker to switch to a different SDR format before
    /// giving up on DMA-BUF.
    #[cfg(target_os = "linux")]
    FallbackDmaBufFormat(nsh_render_core::FrameFormat),
}
