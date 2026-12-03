//! The event channel every attached view is handed: errors, statistics and
//! application events.

use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::{RenderError, RenderStats};

/// A thread-safe destination for render events.
pub type EventSink = Arc<dyn Fn(RenderEvent) + Send + Sync + 'static>;

/// A message emitted by a renderer or the render host.
///
/// `Stats` carries the whole `RenderStats` by value: it is a plain `Copy`
/// value emitted once per displayed frame, and boxing it would allocate on
/// that path for no benefit.
#[derive(Debug, Clone)]
#[non_exhaustive]
#[allow(clippy::large_enum_variant)]
pub enum RenderEvent {
    /// An application-defined event.
    Business {
        /// The event name.
        name: Arc<str>,
        /// Its data payload.
        data: JsonValue,
    },
    /// A host or source error.
    Error(RenderError),
    /// Counters, presenter facts and the last completed diagnostic
    /// second's timings, after a submitted or displayed frame.
    Stats(RenderStats),
}
