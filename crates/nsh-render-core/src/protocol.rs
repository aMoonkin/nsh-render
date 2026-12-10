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
    /// A requested capture finished: the frame's extent and either the path
    /// it was written to or its PNG bytes, base64-encoded.
    pub const CAPTURE_READY: &str = "captureReady";
    /// A host or scene error.
    pub const ERROR: &str = "error";
}

/// The commands a host interprets itself, by their wire names.
pub mod commands {
    /// Drop the application's pending updates and ask it to forget derived
    /// state: the application resends its props next.
    pub const RESET: &str = "reset";
    /// Rebuild whatever the source derives from its device (a bounded
    /// recovery, when it has one).
    pub const RECOVER: &str = "recover";
    /// Capture the next presented frame: `{ requestId, path? }`.
    pub const CAPTURE: &str = "capture";
}

/// The native-component props a host interprets itself.
pub mod props {
    /// Whether a viewport pauses its continuous rendering.
    pub const PAUSED: &str = "paused";
    /// The viewport's frame-rate cap, in frames per second.
    pub const FRAME_RATE: &str = "frameRate";
    /// The viewport's render scale: a multiplier on the physical target
    /// extent, clamped to `0.25..=2.0` and `1.0` when absent.
    pub const RENDER_SCALE: &str = "renderScale";
}

/// The props a host interprets itself, in the order the TypeScript
/// declaration block lists them.
pub const HOST_PROPS: &[&str] = &[props::PAUSED, props::FRAME_RATE, props::RENDER_SCALE];

/// The events every host raises, in the order the TypeScript declaration
/// block lists them.
pub const HOST_EVENTS: &[&str] = &[
    events::DEVICE_READY,
    events::DEVICE_RECOVERED,
    events::OVERLOAD_RECOVERED,
    events::TARGET_CHANGED,
    events::FRAME_STATS,
    events::CAPTURE_READY,
    events::ERROR,
];

/// The commands every host interprets itself, in the order the TypeScript
/// declaration block lists them.
pub const HOST_COMMANDS: &[&str] = &[commands::RESET, commands::RECOVER, commands::CAPTURE];

/// One [`commands::CAPTURE`] request: its correlation id and an optional PNG
/// path to write.
///
/// The path is a plain string so the contract names no filesystem; a host
/// that cannot write files (the browser) returns the PNG bytes instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCommand {
    /// The application's correlation id, echoed by `captureReady`.
    pub request_id: u64,
    /// Where to write the PNG, when the application asked for a file.
    pub path: Option<String>,
}

impl CaptureCommand {
    /// Parses one `capture` command's arguments: `{ requestId, path? }`.
    pub fn parse(args: &JsonValue) -> Result<Self, RenderError> {
        let request_id = args
            .get("requestId")
            .and_then(JsonValue::as_u64)
            .ok_or_else(|| {
                RenderError::invalid(
                    "capture: expected a non-negative integer `requestId` argument",
                )
            })?;
        let path = match args.get("path") {
            None | Some(JsonValue::Null) => None,
            Some(JsonValue::String(path)) if !path.is_empty() => Some(path.clone()),
            Some(_) => {
                return Err(RenderError::invalid(
                    "capture: `path` must be a non-empty string",
                ));
            }
        };
        Ok(Self { request_id, path })
    }
}

/// The `captureReady` payload: the request id, the frame's extent and either
/// the path the PNG was written to or its base64-encoded bytes.
pub fn capture_ready_json(
    request_id: u64,
    width: u32,
    height: u32,
    path: Option<&str>,
    png: Option<&[u8]>,
) -> JsonValue {
    let mut payload = json!({
        "requestId": request_id,
        "width": width,
        "height": height,
    });
    if let Some(path) = path {
        payload["path"] = json!(path);
    }
    if let Some(png) = png {
        payload["pngBase64"] = json!(base64_encode(png));
    }
    payload
}

/// Encodes `bytes` as standard, padded base64.
///
/// The protocol carries a capture's PNG bytes inline; base64 is the one
/// encoding every host and the TypeScript side decode without a dependency.
pub fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let bits = (first << 16) | (second << 8) | third;
        encoded.push(ALPHABET[(bits >> 18) as usize & 63] as char);
        encoded.push(ALPHABET[(bits >> 12) as usize & 63] as char);
        encoded.push(if chunk.len() > 1 {
            ALPHABET[(bits >> 6) as usize & 63] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            ALPHABET[bits as usize & 63] as char
        } else {
            '='
        });
    }
    encoded
}

/// The begin marker of the generated block in `ts/render-component.ts`.
pub const TYPESCRIPT_BEGIN_MARKER: &str = "// @nsh-render-protocol begin";
/// The end marker of the generated block in `ts/render-component.ts`.
pub const TYPESCRIPT_END_MARKER: &str = "// @nsh-render-protocol end";

/// The TypeScript declaration block for the component protocol.
///
/// This is the single Rust source of the wire vocabulary the TSX side sees:
/// the host props, events and commands, their payloads and the statistics
/// keys. `ts/render-component.ts` embeds the returned text verbatim between
/// [`TYPESCRIPT_BEGIN_MARKER`] and [`TYPESCRIPT_END_MARKER`], and the
/// crate's protocol test fails when the two drift apart — a Rust change that
/// never reached the TypeScript half cannot pass CI.
pub fn typescript_declarations() -> String {
    let mut out = String::new();
    out.push_str(TYPESCRIPT_BEGIN_MARKER);
    out.push_str(" (generated from nsh-render-core/src/protocol.rs; do not edit)\n");
    out.push_str(&format!(
        "export const HOST_PROPS = [{}] as const;\n",
        quoted_list(HOST_PROPS)
    ));
    out.push_str("export const HOST_EVENTS = [\n");
    for event in HOST_EVENTS {
        out.push_str(&format!("  \"{event}\",\n"));
    }
    out.push_str("] as const;\n");
    out.push_str(&format!(
        "export const HOST_COMMANDS = [{}] as const;\n",
        quoted_list(HOST_COMMANDS)
    ));
    out.push_str(
        r#"
export type RenderHostProps = {
  /** Pauses frame production; the view keeps its last frame. */
  paused?: boolean;
  /** This viewport's frame-rate cap; without it the domain's fallback applies. */
  frameRate?: number;
  /**
   * Multiplier on the physical target extent, clamped to 0.25-2.0
   * (default 1.0). The effective device scale is the display's pixel ratio
   * times this, so pointer positions stay pixel-exact.
   */
  renderScale?: number;
};

export type FrameStats = {
  submitted: number;
  displayed: number;
  coalesced: number;
  ticks: number;
  rendered: number;
  skippedInvisible: number;
  skippedCapped: number;
  skippedBusy: number;
  tickTimestamp: number;
  tickInterval: number;
  effectiveRate: number;
  presentMode:
    | "iosurface"
    | "sharedTexture"
    | "dmaBuf"
    | "readback"
    | "upload"
    | "webgpuCanvas";
  generation: number;
  targetWidth: number;
  targetHeight: number;
  targetBytes: number;
  poolSlots: number;
  poolInFlight: number;
  presentSkipped: number;
  presentSkippedNotReady: number;
  presentSkippedCompositor: number;
  readbackBytes: number;
  /** Scene-side readback (picks and auxiliary channels), apart from presentation. */
  sceneReadbackBytes: number;
  /** Bytes the shared resource cache holds across the domain. */
  cacheBytes: number;
  updateMs: number;
  updateMsMax: number;
  encodeMs: number;
  encodeMsMax: number;
  /** 95th percentile of the window's CPU encode samples. */
  encodeMsP95: number;
  /** Average GPU frame time from timestamp queries (0 when unsupported). */
  gpuMs: number;
  gpuMsMax: number;
  gpuMsP95: number;
  presentMs: number;
  presentMsMax: number;
  /** 95th percentile of the window's presentation samples. */
  presentMsP95: number;
  slotCycleMs: number;
  slotCycleMsMax: number;
  /** The viewport's render scale (1.0 is native resolution). */
  renderScale: number;
};

/** A finished capture: either the written `path` or the PNG bytes. */
export type CaptureReady = {
  requestId: number;
  width: number;
  height: number;
  path?: string;
  pngBase64?: string;
};

export type RenderHostEvents = {
  deviceReady: {
    domainId: number;
    backend: string;
    adapter: string;
    generation: number;
    /** The Windows adapter LUID the device landed on, when known. */
    adapterLuid?: { high: number; low: number };
    /** Whether frames reach the screen without a CPU copy. */
    zeroCopy?: boolean;
  };
  deviceRecovered: { generation: number; attempts: number; cause: string };
  overloadRecovered: { dropped: number };
  targetChanged: {
    requested: { colorSpace: string; alpha: string; sampleCount: number };
    granted: {
      /** `bgra8` and `rgba8` are SDR; `rgba16f` is HDR. */
      format: "bgra8" | "rgba8" | "rgba16f";
      colorSpace: string;
      alpha: string;
      sampleCount: number;
      maxSize: number;
      copySource: boolean;
    };
    reasons: string[];
  };
  frameStats: FrameStats;
  captureReady: CaptureReady;
  error: { code: string; message: string };
};
"#,
    );
    out.push_str(TYPESCRIPT_END_MARKER);
    out.push('\n');
    out
}

/// `values` as a comma-separated list of quoted strings.
fn quoted_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|value| format!("\"{value}\""))
        .collect::<Vec<_>>()
        .join(", ")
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
        PresentMode::WebGpuCanvas => "webgpuCanvas",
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
        "sceneReadbackBytes": stats.scene_readback_bytes,
        "cacheBytes": stats.cache_bytes,
        "updateMs": stats.update_ms,
        "updateMsMax": stats.update_ms_max,
        "encodeMs": stats.encode_ms,
        "encodeMsMax": stats.encode_ms_max,
        "encodeMsP95": stats.encode_ms_p95,
        "gpuMs": stats.gpu_ms,
        "gpuMsMax": stats.gpu_ms_max,
        "gpuMsP95": stats.gpu_ms_p95,
        "presentMs": stats.present_ms,
        "presentMsMax": stats.present_ms_max,
        "presentMsP95": stats.present_ms_p95,
        "slotCycleMs": stats.slot_cycle_ms,
        "slotCycleMsMax": stats.slot_cycle_ms_max,
        "renderScale": stats.render_scale,
    })
}

/// The `error` event payload, the only constructor of its two keys.
pub fn error_json(error: &RenderError) -> JsonValue {
    json!({ "code": error.code, "message": error.message })
}

#[cfg(test)]
mod tests;
