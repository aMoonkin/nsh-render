//! The messages a worker's channel carries.

use nsh_render::{PhysicalSize, SceneUpdate};
use std::time::Instant;

/// What a worker's channel carries. `Tick`, `Visible` and `Wake` are the
/// clock's; the rest are the application's.
#[derive(Debug)]
pub(crate) enum WorkerMessage {
    Update(SceneUpdate),
    Resize(PhysicalSize),
    Continuous(bool),
    /// One vsync of the domain's logical clock: the platform clock's
    /// timestamp and the vsync's period, both in seconds, and when the
    /// domain queued the tick (the pacing log's latency base).
    Tick {
        now: f64,
        interval: f64,
        queued_at: Instant,
    },
    /// The platform showed or hid the viewport.
    Visible(bool),
    /// The viewport's frame-rate cap changed (`None`: the domain fallback).
    FrameRate(Option<u32>),
    /// The viewport's logical-to-physical scale changed.
    ScaleFactor(f32),
    /// Wakes a blocked worker without a tick (a lost or replaced device).
    Wake,
    /// The application dropped its state or asked to start over: pending
    /// updates are stale by definition.
    Reset,
    Shutdown,
}
