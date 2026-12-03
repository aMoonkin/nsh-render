//! The host-interpreted props: `paused`, `frameRate` and `renderScale`,
//! plus the physical-extent/effective-scale rule the hosts share.

use std::sync::atomic::{AtomicBool, Ordering};

use nsh_render_core::{PhysicalSize, protocol::props};
use serde_json::Value as JsonValue;

/// The smallest render scale a host accepts.
pub const MIN_RENDER_SCALE: f32 = 0.25;
/// The largest render scale a host accepts.
pub const MAX_RENDER_SCALE: f32 = 2.0;
/// The render scale a missing or invalid prop means.
pub const DEFAULT_RENDER_SCALE: f32 = 1.0;

/// What a native-component prop means to the render host.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HostProp {
    /// `paused`: the viewport stops continuous rendering.
    Paused(bool),
    /// `frameRate`: the viewport's cap (`None` when the value is absent or
    /// invalid: the domain-level fallback).
    FrameRate(Option<u32>),
    /// `renderScale`: the multiplier on the target's physical extent
    /// (`None` when absent or invalid: native resolution). A finite value
    /// is clamped to [`MIN_RENDER_SCALE`]`..=`[`MAX_RENDER_SCALE`].
    RenderScale(Option<f32>),
    /// A prop the host forwards to the scene untouched.
    Unknown,
}

/// The render scale a parsed prop means, with a missing value as 1.0.
pub fn render_scale(scale: Option<f32>) -> f32 {
    scale.unwrap_or(DEFAULT_RENDER_SCALE)
}

/// The physical target extent for `logical` points at `display_scale` and
/// `render_scale`: `round(logical × display_scale × render_scale)`.
///
/// The same product is the *effective* scale a source sees, so a scene that
/// converts logical pointer positions to texels (`position × scale`) lands
/// on exactly the texel the presenter rendered there.
pub fn physical_size(
    logical_width: f64,
    logical_height: f64,
    display_scale: f64,
    render_scale: f32,
) -> PhysicalSize {
    let scale = display_scale * f64::from(render_scale);
    PhysicalSize::new(
        (logical_width * scale).round().max(0.0) as u32,
        (logical_height * scale).round().max(0.0) as u32,
    )
}

/// The effective scale factor a source sees: `display_scale × render_scale`.
pub fn effective_scale(display_scale: f64, render_scale: f32) -> f32 {
    (display_scale * f64::from(render_scale)) as f32
}

static INVALID_FRAME_RATE_WARNED: AtomicBool = AtomicBool::new(false);
static INVALID_RENDER_SCALE_WARNED: AtomicBool = AtomicBool::new(false);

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
            props::RENDER_SCALE => {
                let scale = value.and_then(JsonValue::as_f64).and_then(|scale| {
                    (scale.is_finite() && scale > 0.0)
                        .then(|| (scale as f32).clamp(MIN_RENDER_SCALE, MAX_RENDER_SCALE))
                });
                if value.is_some_and(|value| !value.is_null())
                    && scale.is_none()
                    && !INVALID_RENDER_SCALE_WARNED.swap(true, Ordering::Relaxed)
                {
                    log::warn!(
                        "ignoring renderScale={value:?}: expected a finite number of at least \
                         0.0"
                    );
                }
                HostProp::RenderScale(scale)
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
    fn render_scale_is_validated_and_clamped() {
        assert_eq!(
            HostProp::parse("renderScale", Some(&json!(1.5))),
            HostProp::RenderScale(Some(1.5))
        );
        // A finite value outside the range is clamped, never silently used
        // as the value the application asked for.
        assert_eq!(
            HostProp::parse("renderScale", Some(&json!(0.1))),
            HostProp::RenderScale(Some(MIN_RENDER_SCALE))
        );
        assert_eq!(
            HostProp::parse("renderScale", Some(&json!(8.0))),
            HostProp::RenderScale(Some(MAX_RENDER_SCALE))
        );
        // Absent, null, non-numeric, zero and non-finite all mean native
        // resolution.
        for value in [None, Some(json!(null)), Some(json!("2")), Some(json!(0))] {
            assert_eq!(
                HostProp::parse("renderScale", value.as_ref()),
                HostProp::RenderScale(None)
            );
        }
        assert_eq!(render_scale(None), DEFAULT_RENDER_SCALE);
        assert_eq!(render_scale(Some(0.5)), 0.5);
    }

    #[test]
    fn the_physical_size_folds_both_scales_together() {
        let size = physical_size(100.0, 50.0, 2.0, 1.0);
        assert_eq!(size, PhysicalSize::new(200, 100));
        let reduced = physical_size(100.0, 50.0, 2.0, 0.5);
        assert_eq!(reduced, PhysicalSize::new(100, 50));
        let supersampled = physical_size(100.0, 50.0, 2.0, 1.5);
        assert_eq!(supersampled, PhysicalSize::new(300, 150));
        // The effective scale is the same product the extent used, so a
        // logical pick maps to the texel that was drawn there.
        assert_eq!(effective_scale(2.0, 1.5), 3.0);
        assert_eq!(physical_size(0.0, 0.0, 2.0, 1.0), PhysicalSize::default());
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
