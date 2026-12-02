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
            "coalesced",
            "displayed",
            "effectiveRate",
            "encodeMs",
            "encodeMsMax",
            "generation",
            "poolInFlight",
            "poolSlots",
            "presentMode",
            "presentMs",
            "presentMsMax",
            "presentSkipped",
            "presentSkippedCompositor",
            "presentSkippedNotReady",
            "readbackBytes",
            "rendered",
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
