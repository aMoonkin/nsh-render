//! The host-interpreted props: `paused` and `frameRate`.

use std::sync::atomic::{AtomicBool, Ordering};

use nsh_render_core::protocol::props;
use serde_json::Value as JsonValue;

/// What a native-component prop means to the render host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostProp {
    /// `paused`: the viewport stops continuous rendering.
    Paused(bool),
    /// `frameRate`: the viewport's cap (`None` when the value is absent or
    /// invalid: the domain-level fallback).
    FrameRate(Option<u32>),
    /// A prop the host forwards to the scene untouched.
    Unknown,
}

static INVALID_FRAME_RATE_WARNED: AtomicBool = AtomicBool::new(false);

impl HostProp {
    /// Interprets one native-component prop.
    ///
    /// A `frameRate` that is present but not a finite number at least 1 is
    /// treated as absent (the domain fallback) and warned about once:
    /// silently filtering a bad value makes a wrong cap look deliberate.
    pub fn parse(name: &str, value: Option<&JsonValue>) -> HostProp {
        match name {
            props::PAUSED => HostProp::Paused(value.and_then(JsonValue::as_bool).unwrap_or(false)),
            props::FRAME_RATE => {
                let rate = value
                    .and_then(JsonValue::as_f64)
                    .map(|rate| rate.round() as u32)
                    .filter(|rate| *rate >= 1);
                if value.is_some_and(|value| !value.is_null())
                    && rate.is_none()
                    && !INVALID_FRAME_RATE_WARNED.swap(true, Ordering::Relaxed)
                {
                    log::warn!(
                        "ignoring frameRate={value:?}: expected a number of frames per second >= 1"
                    );
                }
                HostProp::FrameRate(rate)
            }
            _ => HostProp::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paused_maps_to_its_boolean() {
        assert_eq!(
            HostProp::parse("paused", Some(&json!(true))),
            HostProp::Paused(true)
        );
        assert_eq!(
            HostProp::parse("paused", Some(&json!(false))),
            HostProp::Paused(false)
        );
        // A missing or non-boolean value means "not paused", as before.
        assert_eq!(HostProp::parse("paused", None), HostProp::Paused(false));
        assert_eq!(
            HostProp::parse("paused", Some(&json!("yes"))),
            HostProp::Paused(false)
        );
    }

    #[test]
    fn frame_rate_rounds_and_rejects_values_below_one() {
        assert_eq!(
            HostProp::parse("frameRate", Some(&json!(59.6))),
            HostProp::FrameRate(Some(60))
        );
        assert_eq!(
            HostProp::parse("frameRate", Some(&json!(0))),
            HostProp::FrameRate(None)
        );
        assert_eq!(
            HostProp::parse("frameRate", Some(&json!("fast"))),
            HostProp::FrameRate(None)
        );
        assert_eq!(
            HostProp::parse("frameRate", None),
            HostProp::FrameRate(None)
        );
    }

    #[test]
    fn other_props_are_unknown_to_the_host() {
        assert_eq!(
            HostProp::parse("shading", Some(&json!("normals"))),
            HostProp::Unknown
        );
        assert_eq!(
            HostProp::parse("turntable", Some(&json!(true))),
            HostProp::Unknown
        );
    }
}
