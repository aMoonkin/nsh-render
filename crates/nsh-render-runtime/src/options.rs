//! Backend-neutral device options an application asks for.

#[cfg(target_os = "windows")]
use nsh_render_core::AdapterLuid;
use nsh_render_core::{AlphaMode, ColorSpace};

/// Backend-neutral device options an application asks for.
///
/// An application states what it wants from the renderer without naming a
/// backend or a device API. A backend maps these onto its own options and
/// may grant less than requested: [`sample_count`](Self::sample_count),
/// [`color_space`](Self::color_space) and [`alpha`](Self::alpha) are wishes,
/// and the granted values are backend capabilities reported through
/// `targetChanged`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderOptions {
    /// Requested multisample count (1: none). A backend may grant less.
    pub sample_count: u32,
    /// The preferred color space of the final target. [`ColorSpace::Hdr`]
    /// asks for an extended-linear-sRGB half-float target; a presenter or
    /// adapter that cannot carry it grants sRGB and reports the downgrade.
    pub color_space: ColorSpace,
    /// How the target's alpha composes with what is behind the viewport.
    pub alpha: AlphaMode,
    /// Which adapter to use, when the platform can express a preference.
    pub adapter: AdapterPreference,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            sample_count: 1,
            color_space: ColorSpace::Srgb,
            alpha: AlphaMode::Opaque,
            adapter: AdapterPreference::Auto,
        }
    }
}

/// Which adapter a renderer should use, when the platform can express a
/// preference.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AdapterPreference {
    /// Let the backend pick its default adapter.
    #[default]
    Auto,
    /// The Windows adapter with this LUID: a presenter that shares GPU
    /// objects with the host only works when both devices sit on the same
    /// adapter.
    #[cfg(target_os = "windows")]
    Luid(AdapterLuid),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_requests_one_sample_on_the_default_adapter() {
        let options = RenderOptions::default();
        assert_eq!(options.sample_count, 1);
        assert_eq!(options.color_space, ColorSpace::Srgb);
        assert_eq!(options.alpha, AlphaMode::Opaque);
        assert_eq!(options.adapter, AdapterPreference::Auto);
    }
}
