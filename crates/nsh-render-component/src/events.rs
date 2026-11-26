//! Forwarding a worker's events to a native component's emit function.

use std::sync::Arc;

use nsh_render_core::protocol::events;
use nsh_render_core::{error_json, stats_json};
use nsh_render_wgpu::{EventSink, RenderEvent};
use serde_json::Value as JsonValue;

/// Builds the event sink of a native component. Business events keep their
/// name and payload; an error and the frame statistics are serialized by
/// [`nsh_render_core::error_json`] and [`nsh_render_core::stats_json`], so both hosts
/// emit exactly the same keys.
pub fn forward_event(emit: impl Fn(&str, JsonValue) + Send + Sync + 'static) -> EventSink {
    let emit = Arc::new(emit);
    Arc::new(move |event: RenderEvent| match event {
        RenderEvent::Business { name, data } => emit(&name, data),
        RenderEvent::Error(error) => emit(events::ERROR, error_json(&error)),
        RenderEvent::Stats(stats) => emit(events::FRAME_STATS, stats_json(stats)),
        _ => {}
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nsh_render_core::protocol::codes;
    use nsh_render_core::{RenderError, RenderStats};
    use serde_json::json;

    use super::*;

    #[test]
    fn every_event_variant_reaches_the_host_with_its_wire_name() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = forward_event({
            let seen = seen.clone();
            move |name, data| {
                seen.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((name.to_owned(), data));
            }
        });
        sink(RenderEvent::Business {
            name: "selectionChanged".into(),
            data: json!({ "id": 1 }),
        });
        sink(RenderEvent::Error(RenderError::new(
            codes::DEVICE_LOST,
            "lost",
        )));
        sink(RenderEvent::Stats(RenderStats {
            submitted: 3,
            ..RenderStats::default()
        }));
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[0].0, "selectionChanged");
        assert_eq!(seen[0].1, json!({ "id": 1 }));
        assert_eq!(seen[1].0, "error");
        assert_eq!(seen[1].1["code"], "ERR_NSH_RENDER_DEVICE_LOST");
        assert_eq!(seen[1].1["message"], "lost");
        assert_eq!(seen[2].0, "frameStats");
        assert_eq!(seen[2].1["submitted"], 3);
    }
}
