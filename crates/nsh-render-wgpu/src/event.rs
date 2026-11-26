//! The system events a worker emits, with their wire payloads built from
//! typed fields instead of inline `json!` calls.
//!
//! `RenderEvent` stays as it is (`Business` carries these system events
//! too, for compatibility), but every payload is constructed in one place,
//! and the event name comes from [`nsh_render_core::protocol::events`]. A field
//! name can therefore only change here, and the golden tests below pin each
//! name and key set the TypeScript side sees.

use nsh_render_core::protocol::events;
use serde_json::{Value as JsonValue, json};

use crate::{AdapterLuid, EventSink, RenderEvent, TargetCapabilities, TargetPreference};

/// One system event's wire form: its name and its JSON payload.
pub(crate) trait WireEvent {
    /// The event's protocol name and payload.
    fn wire(&self) -> (&'static str, JsonValue);
}

/// Sends one system event through a worker's event sink.
pub(crate) fn emit(event_sink: &EventSink, event: &impl WireEvent) {
    let (name, data) = event.wire();
    (event_sink)(RenderEvent::Business {
        name: name.into(),
        data,
    });
}

/// The first device of a worker: domain, backend, adapter and whether frames
/// reach the presenter without a CPU copy.
pub(crate) struct DeviceReady {
    pub(crate) domain_id: u64,
    pub(crate) backend: wgpu::Backend,
    pub(crate) adapter: String,
    pub(crate) adapter_luid: Option<AdapterLuid>,
    pub(crate) generation: u64,
    pub(crate) zero_copy: bool,
}

impl WireEvent for DeviceReady {
    fn wire(&self) -> (&'static str, JsonValue) {
        let mut payload = json!({
            "domainId": self.domain_id,
            "backend": self.backend.to_str(),
            "adapter": self.adapter,
            "generation": self.generation,
            "zeroCopy": self.zero_copy,
        });
        // The LUID is Windows-only and omitted elsewhere, exactly as before.
        if let Some(luid) = self.adapter_luid {
            payload["adapterLuid"] = json!({ "high": luid.high, "low": luid.low });
        }
        (events::DEVICE_READY, payload)
    }
}

/// A bounded recovery succeeded: the new generation, attempts and cause.
pub(crate) struct DeviceRecovered {
    pub(crate) generation: u64,
    pub(crate) attempts: u32,
    pub(crate) cause: &'static str,
}

impl WireEvent for DeviceRecovered {
    fn wire(&self) -> (&'static str, JsonValue) {
        (
            events::DEVICE_RECOVERED,
            json!({
                "generation": self.generation,
                "attempts": self.attempts,
                "cause": self.cause,
            }),
        )
    }
}

/// The granted target capabilities differ from the requested ones.
pub(crate) struct TargetChanged<'a> {
    pub(crate) requested: &'a TargetPreference,
    pub(crate) granted: &'a TargetCapabilities,
    pub(crate) reasons: &'a [&'static str],
}

impl WireEvent for TargetChanged<'_> {
    fn wire(&self) -> (&'static str, JsonValue) {
        (
            events::TARGET_CHANGED,
            json!({
                "requested": self.requested.json(),
                "granted": self.granted.json(),
                "reasons": self.reasons,
            }),
        )
    }
}

/// An overload episode ended: how many updates it dropped.
pub(crate) struct OverloadRecovered {
    pub(crate) dropped: u64,
}

impl WireEvent for OverloadRecovered {
    fn wire(&self) -> (&'static str, JsonValue) {
        (
            events::OVERLOAD_RECOVERED,
            json!({ "dropped": self.dropped }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_render_core::protocol::codes;

    /// The payload's keys, sorted, for an exact key-set assertion.
    fn keys(payload: &JsonValue) -> Vec<&str> {
        let mut keys: Vec<&str> = payload
            .as_object()
            .expect("a wire payload is a JSON object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    #[test]
    fn device_ready_keeps_its_name_and_keys() {
        let ready = DeviceReady {
            domain_id: 3,
            backend: wgpu::Backend::Metal,
            adapter: "Apple M3".to_owned(),
            adapter_luid: None,
            generation: 2,
            zero_copy: true,
        };
        let (name, payload) = ready.wire();
        assert_eq!(name, "deviceReady");
        assert_eq!(
            keys(&payload),
            ["adapter", "backend", "domainId", "generation", "zeroCopy"]
        );
        assert_eq!(payload["domainId"], 3);
        assert_eq!(payload["backend"], "metal");
        assert_eq!(payload["adapter"], "Apple M3");
        assert_eq!(payload["generation"], 2);
        assert_eq!(payload["zeroCopy"], true);
        // The LUID is added only when the adapter reports one.
        let ready = DeviceReady {
            adapter_luid: Some(AdapterLuid::new(7, 9)),
            ..ready
        };
        let (_, payload) = ready.wire();
        assert_eq!(
            keys(&payload),
            [
                "adapter",
                "adapterLuid",
                "backend",
                "domainId",
                "generation",
                "zeroCopy"
            ]
        );
        assert_eq!(payload["adapterLuid"], json!({ "high": 7, "low": 9 }));
    }

    #[test]
    fn device_recovered_keeps_its_name_and_keys() {
        let (name, payload) = DeviceRecovered {
            generation: 4,
            attempts: 2,
            cause: codes::DEVICE_LOST,
        }
        .wire();
        assert_eq!(name, "deviceRecovered");
        assert_eq!(keys(&payload), ["attempts", "cause", "generation"]);
        assert_eq!(payload["generation"], 4);
        assert_eq!(payload["attempts"], 2);
        assert_eq!(payload["cause"], "ERR_NSH_RENDER_DEVICE_LOST");
    }

    #[test]
    fn target_changed_keeps_its_name_and_keys() {
        let (name, payload) = TargetChanged {
            requested: &TargetPreference::default(),
            granted: &TargetCapabilities {
                format: wgpu::TextureFormat::Bgra8Unorm,
                color_space: crate::ColorSpace::Srgb,
                alpha: crate::AlphaMode::Opaque,
                sample_count: 1,
                max_size: 8192,
                copy_source: true,
            },
            reasons: &["msaa-not-implemented"],
        }
        .wire();
        assert_eq!(name, "targetChanged");
        assert_eq!(keys(&payload), ["granted", "reasons", "requested"]);
        assert_eq!(
            keys(&payload["requested"]),
            ["alpha", "colorSpace", "sampleCount"]
        );
        assert_eq!(
            keys(&payload["granted"]),
            [
                "alpha",
                "colorSpace",
                "copySource",
                "format",
                "maxSize",
                "sampleCount"
            ]
        );
        assert_eq!(payload["reasons"], json!(["msaa-not-implemented"]));
    }

    #[test]
    fn overload_recovered_keeps_its_name_and_keys() {
        let (name, payload) = OverloadRecovered { dropped: 5 }.wire();
        assert_eq!(name, "overloadRecovered");
        assert_eq!(keys(&payload), ["dropped"]);
        assert_eq!(payload["dropped"], 5);
    }
}
