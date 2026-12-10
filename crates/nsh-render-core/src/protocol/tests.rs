use super::*;
use crate::frame::PhysicalSize;

#[test]
fn stats_json_reports_a_stable_key_set() {
    let stats = RenderStats {
        submitted: 7,
        generation: 2,
        target: PhysicalSize::new(64, 32),
        ..RenderStats::default()
    };
    let payload = stats_json(stats);
    let object = payload.as_object().expect("stats are a JSON object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "cacheBytes",
            "coalesced",
            "displayed",
            "effectiveRate",
            "encodeMs",
            "encodeMsMax",
            "encodeMsP95",
            "generation",
            "gpuMs",
            "gpuMsMax",
            "gpuMsP95",
            "poolInFlight",
            "poolSlots",
            "presentMode",
            "presentMs",
            "presentMsMax",
            "presentMsP95",
            "presentSkipped",
            "presentSkippedCompositor",
            "presentSkippedNotReady",
            "readbackBytes",
            "renderScale",
            "rendered",
            "sceneReadbackBytes",
            "skippedBusy",
            "skippedCapped",
            "skippedInvisible",
            "slotCycleMs",
            "slotCycleMsMax",
            "submitted",
            "targetBytes",
            "targetHeight",
            "targetWidth",
            "tickInterval",
            "tickTimestamp",
            "ticks",
            "updateMs",
            "updateMsMax",
        ]
    );
    assert_eq!(payload["submitted"], 7);
    assert_eq!(payload["generation"], 2);
    assert_eq!(payload["targetWidth"], 64);
    assert_eq!(payload["targetHeight"], 32);
}

#[test]
fn stats_json_maps_the_present_mode() {
    let payload = |mode| {
        let stats = RenderStats {
            present_mode: mode,
            ..RenderStats::default()
        };
        stats_json(stats)["presentMode"].clone()
    };
    assert_eq!(payload(PresentMode::IoSurface), "iosurface");
    assert_eq!(payload(PresentMode::SharedTexture), "sharedTexture");
    assert_eq!(payload(PresentMode::DmaBuf), "dmaBuf");
    assert_eq!(payload(PresentMode::Readback), "readback");
    assert_eq!(payload(PresentMode::Upload), "upload");
    assert_eq!(payload(PresentMode::WebGpuCanvas), "webgpuCanvas");
}

#[test]
fn error_json_carries_exactly_the_code_and_message() {
    let error = RenderError::new(codes::DEVICE_LOST, "the GPU device was lost");
    let payload = error_json(&error);
    assert_eq!(
        payload,
        serde_json::json!({
            "code": "ERR_NSH_RENDER_DEVICE_LOST",
            "message": "the GPU device was lost",
        })
    );
}

#[test]
fn the_wire_constants_agree_with_the_declaration_lists() {
    assert_eq!(HOST_PROPS, ["paused", "frameRate", "renderScale"]);
    assert_eq!(
        HOST_EVENTS,
        [
            "deviceReady",
            "deviceRecovered",
            "overloadRecovered",
            "targetChanged",
            "frameStats",
            "captureReady",
            "error",
        ]
    );
    assert_eq!(HOST_COMMANDS, ["reset", "recover", "capture"]);
}

#[test]
fn a_capture_command_needs_a_request_id_and_takes_an_optional_path() {
    let parsed = CaptureCommand::parse(&serde_json::json!({ "requestId": 7 })).unwrap();
    assert_eq!(
        parsed,
        CaptureCommand {
            request_id: 7,
            path: None
        }
    );
    let parsed =
        CaptureCommand::parse(&serde_json::json!({ "requestId": 9, "path": "/tmp/a.png" }))
            .unwrap();
    assert_eq!(parsed.path.as_deref(), Some("/tmp/a.png"));
    assert!(CaptureCommand::parse(&serde_json::json!({ "path": "/tmp/a.png" })).is_err());
    assert!(CaptureCommand::parse(&serde_json::json!({ "requestId": -1 })).is_err());
    assert!(CaptureCommand::parse(&serde_json::json!({ "requestId": 1, "path": 3 })).is_err());
}

#[test]
fn base64_matches_the_standard_padding_rules() {
    assert_eq!(base64_encode(b""), "");
    assert_eq!(base64_encode(b"f"), "Zg==");
    assert_eq!(base64_encode(b"fo"), "Zm8=");
    assert_eq!(base64_encode(b"foo"), "Zm9v");
    assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
    assert_eq!(base64_encode(&[0, 255, 128]), "AP+A");
}

#[test]
fn capture_ready_carries_the_path_or_the_png_bytes() {
    let with_path = capture_ready_json(3, 64, 32, Some("/tmp/frame.png"), None);
    assert_eq!(
        with_path,
        serde_json::json!({
            "requestId": 3,
            "width": 64,
            "height": 32,
            "path": "/tmp/frame.png",
        })
    );
    let with_bytes = capture_ready_json(4, 2, 1, None, Some(&[1, 2, 3]));
    assert_eq!(
        with_bytes,
        serde_json::json!({
            "requestId": 4,
            "width": 2,
            "height": 1,
            "pngBase64": "AQID",
        })
    );
}

/// The TypeScript half is generated from this module: the committed file
/// must embed the block verbatim, exactly once. A Rust-side protocol change
/// that never reached `ts/render-component.ts` fails here.
#[test]
fn the_typescript_declarations_are_in_sync() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../ts/render-component.ts");
    let source =
        std::fs::read_to_string(path).unwrap_or_else(|error| panic!("cannot read {path}: {error}"));
    // Normalize CRLF checkouts on Windows (`core.autocrlf = true`) so the
    // parity check compares the generated block rather than host line endings.
    let normalized = source.replace("\r\n", "\n");
    assert_eq!(
        normalized.matches(TYPESCRIPT_BEGIN_MARKER).count(),
        1,
        "{path} must embed exactly one generated block"
    );
    assert_eq!(
        normalized.matches(TYPESCRIPT_END_MARKER).count(),
        1,
        "{path} must close exactly one generated block"
    );
    assert!(
        normalized.contains(&typescript_declarations()),
        "{path} is out of sync with nsh-render-core::protocol::typescript_declarations()"
    );
}

/// Every `frameStats` key the runtime emits is declared in the generated
/// `FrameStats` type, so a new statistic cannot reach TypeScript undeclared.
#[test]
fn the_typescript_frame_stats_declare_every_emitted_key() {
    let stats = stats_json(RenderStats::default());
    let object = stats.as_object().expect("stats are a JSON object");
    let declarations = typescript_declarations();
    let start = declarations
        .find("export type FrameStats = {")
        .expect("the FrameStats declaration");
    let end = declarations[start..]
        .find("\n};")
        .map(|offset| start + offset)
        .expect("the FrameStats declaration's end");
    let block = &declarations[start..end];
    for key in object.keys() {
        assert!(
            block.contains(&format!("\n  {key}:")),
            "FrameStats does not declare `{key}`"
        );
    }
}
