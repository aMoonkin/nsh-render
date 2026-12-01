//! The wire vocabulary shared by every host and its application.
//!
//! This module is the single owner of the native-component protocol names:
//! the events and props a host emits or receives, the stable error codes in
//! [`codes`], and the two JSON payload constructors every platform uses
//! ([`stats_json`], [`error_json`]). The TypeScript half of an app sees
//! exactly these strings; changing one here changes the wire.

use serde_json::{Value as JsonValue, json};

use crate::error::RenderError;
use crate::presentation::PresentMode;
use crate::stats::RenderStats;

/// The events a render host emits, by their wire names.
pub mod events {
    /// The first device of a worker: domain, backend, adapter and whether
    /// frames reach the presenter without a CPU copy.
    pub const DEVICE_READY: &str = "deviceReady";
    /// A bounded recovery succeeded: the new generation, attempts and the
    /// cause it recovered from.
    pub const DEVICE_RECOVERED: &str = "deviceRecovered";
    /// The granted target capabilities differ from the requested ones.
    pub const TARGET_CHANGED: &str = "targetChanged";
    /// An overload episode ended: how many updates it dropped.
    pub const OVERLOAD_RECOVERED: &str = "overloadRecovered";
    /// The worker's frame statistics after a submitted or displayed frame.
    pub const FRAME_STATS: &str = "frameStats";
    /// A host or scene error.
    pub const ERROR: &str = "error";
}

/// The native-component props a host interprets itself.
pub mod props {
    /// Whether a viewport pauses its continuous rendering.
    pub const PAUSED: &str = "paused";
    /// The viewport's frame-rate cap, in frames per second.
    pub const FRAME_RATE: &str = "frameRate";
}

/// The stable machine-readable error codes.
pub mod codes {
    /// The platform cannot provide a required feature.
    pub const FEATURE_UNAVAILABLE: &str = "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM";
    /// The caller asked for an operation that cannot be performed.
    pub const INVALID_OPERATION: &str = "ERR_NSH_RENDER_INVALID_OPERATION";
    /// A bounded resource (channel, queue, target size) would exceed its quota.
    pub const QUOTA_EXCEEDED: &str = "ERR_NSH_QUOTA_EXCEEDED";
    /// The GPU device was lost or replaced.
    pub const DEVICE_LOST: &str = "ERR_NSH_RENDER_DEVICE_LOST";
    /// Device recovery ran out of attempts.
    pub const RECOVERY_EXHAUSTED: &str = "ERR_NSH_RENDER_RECOVERY_EXHAUSTED";
    /// A readback request asks for more bytes than the limit.
    pub const READBACK_TOO_LARGE: &str = "ERR_NSH_RENDER_READBACK_TOO_LARGE";
    /// A readback request leaves the source texture.
    pub const READBACK_OUT_OF_BOUNDS: &str = "ERR_NSH_RENDER_READBACK_OUT_OF_BOUNDS";
    /// A readback request names a format the service cannot copy.
    pub const READBACK_UNSUPPORTED_FORMAT: &str = "ERR_NSH_RENDER_READBACK_UNSUPPORTED_FORMAT";
    /// A diagnostic switch forced a failure.
    pub const FORCED_FAILURE: &str = "ERR_NSH_RENDER_FORCED_FAILURE";
}

/// The `frameStats` event payload for [`RenderStats`], shared by every
/// platform presenter so all of them report the same keys.
///
/// `presentMode` names the zero-copy paths only when one is really in use:
/// a mode this build does not know yet is reported as `readback` rather
/// than as a zero-copy path it may not be.
pub fn stats_json(stats: RenderStats) -> JsonValue {
    let present_mode = match stats.present_mode {
        PresentMode::IoSurface => "iosurface",
        PresentMode::SharedTexture => "sharedTexture",
        PresentMode::DmaBuf => "dmaBuf",
        PresentMode::Readback => "readback",
        PresentMode::Upload => "upload",
        // A mode this build does not know yet: report it as readback
        // rather than as a zero-copy path it may not be. Unreachable only
        // because the defining crate sees every variant of the
        // `#[non_exhaustive]` enum; keep the fallback for the next one.
        #[allow(unreachable_patterns)]
        _ => "readback",
    };
    json!({
        "submitted": stats.submitted,
        "displayed": stats.displayed,
        "coalesced": stats.coalesced,
        "ticks": stats.ticks,
        "rendered": stats.rendered,
        "skippedInvisible": stats.skipped_invisible,
        "skippedCapped": stats.skipped_capped,
        "skippedBusy": stats.skipped_busy,
        "tickTimestamp": stats.tick_timestamp,
        "tickInterval": stats.tick_interval,
        "effectiveRate": stats.effective_rate,
        "presentMode": present_mode,
        "generation": stats.generation,
        "targetWidth": stats.target.width,
        "targetHeight": stats.target.height,
        "targetBytes": stats.target_bytes,
        "poolSlots": stats.pool_slots,
        "poolInFlight": stats.pool_in_flight,
        "presentSkipped": stats.present_skipped,
        "presentSkippedNotReady": stats.present_skipped_not_ready,
        "presentSkippedCompositor": stats.present_skipped_compositor,
        "readbackBytes": stats.readback_bytes,
        "updateMs": stats.update_ms,
        "updateMsMax": stats.update_ms_max,
        "encodeMs": stats.encode_ms,
        "encodeMsMax": stats.encode_ms_max,
        "presentMs": stats.present_ms,
        "presentMsMax": stats.present_ms_max,
        "slotCycleMs": stats.slot_cycle_ms,
        "slotCycleMsMax": stats.slot_cycle_ms_max,
    })
}

/// The `error` event payload, the only constructor of its two keys.
pub fn error_json(error: &RenderError) -> JsonValue {
    json!({ "code": error.code, "message": error.message })
}

#[cfg(test)]
mod tests;
