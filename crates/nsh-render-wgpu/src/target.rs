//! The final render target's capability contract.
//!
//! A capability is a fact and a preference is a wish: the platform can only
//! answer truthfully what it actually grants, and the application decides
//! whether it can render under that answer. The domain resolves the
//! preference once at creation ([`resolve`]); every gap between the two is
//! reported with a spelled-out reason, never silently substituted. An
//! application that cannot render under the granted capabilities fails its
//! own `setup` with a `RenderError` — no new fatal error path exists for
//! downgrades.

use serde_json::{Value as JsonValue, json};

/// The color space of the final target's texels.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColorSpace {
    /// Standard sRGB, what every current presenter shows.
    #[default]
    Srgb,
    /// Linear values shown without conversion.
    Linear,
}

impl ColorSpace {
    fn label(self) -> &'static str {
        match self {
            Self::Srgb => "srgb",
            Self::Linear => "linear",
        }
    }
}

/// How the final target's alpha composes with what is behind the viewport.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AlphaMode {
    /// The target covers the viewport; alpha is ignored.
    #[default]
    Opaque,
    /// The target composites over the window with premultiplied alpha.
    Premultiplied,
}

impl AlphaMode {
    fn label(self) -> &'static str {
        match self {
            Self::Opaque => "opaque",
            Self::Premultiplied => "premultiplied",
        }
    }
}

/// The application's preference for the final render target.
///
/// Construct with `..Default::default()`: every field not named keeps the
/// value the platform is known to grant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetPreference {
    /// The preferred color space (default sRGB).
    pub color_space: ColorSpace,
    /// The preferred alpha mode (default opaque).
    pub alpha: AlphaMode,
    /// The preferred sample count for multisampled presentation (default 1).
    pub sample_count: u32,
}

impl Default for TargetPreference {
    fn default() -> Self {
        Self {
            color_space: ColorSpace::Srgb,
            alpha: AlphaMode::Opaque,
            sample_count: 1,
        }
    }
}

impl TargetPreference {
    /// The `requested` half of a `targetChanged` event, as camelCase JSON.
    pub(crate) fn json(&self) -> JsonValue {
        json!({
            "colorSpace": self.color_space.label(),
            "alpha": self.alpha.label(),
            "sampleCount": self.sample_count,
        })
    }
}

/// What the platform actually grants for the final render target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TargetCapabilities {
    /// The target format: always the platform's presentation format, not
    /// requestable in this version.
    pub format: wgpu::TextureFormat,
    /// The granted color space.
    pub color_space: ColorSpace,
    /// The granted alpha mode.
    pub alpha: AlphaMode,
    /// The granted sample count.
    pub sample_count: u32,
    /// The maximum target side: the `WgpuOptions::max_side` quota.
    pub max_size: u32,
    /// Whether the final target can be copied out. It is always readable
    /// today because the CPU-readback presenter copies every frame from
    /// it; the IOSurface presenter hands the surface to Core Animation
    /// instead, so the permission is unused there. Picking reads the
    /// scene's own id texture, not this target.
    pub copy_source: bool,
}

impl TargetCapabilities {
    /// The capabilities as camelCase JSON, for the `targetChanged` event
    /// and logs.
    pub fn json(&self) -> JsonValue {
        json!({
            "format": format!("{:?}", self.format),
            "colorSpace": self.color_space.label(),
            "alpha": self.alpha.label(),
            "sampleCount": self.sample_count,
            "maxSize": self.max_size,
            "copySource": self.copy_source,
        })
    }
}

/// The platform's presentation format: the only final format this version
/// grants, so it is not part of the preference.
pub(crate) fn platform_format() -> wgpu::TextureFormat {
    #[cfg(target_vendor = "apple")]
    {
        wgpu::TextureFormat::Bgra8Unorm
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        wgpu::TextureFormat::Rgba8Unorm
    }
}

/// Resolves `preference` against what the platform grants, with the reason
/// for every downgrade. Reasons are in a stable order — color space, alpha,
/// sample count — so tests and logs can rely on it.
///
/// This version implements none of the negotiable dimensions yet: HDR,
/// MSAA and transparent windows exist only as a request → grant + reason
/// pair, and every preference beyond the defaults is granted the default.
pub(crate) fn resolve(
    preference: TargetPreference,
    max_size: u32,
    platform_format: wgpu::TextureFormat,
) -> (TargetCapabilities, Vec<&'static str>) {
    let mut reasons = Vec::new();
    let color_space = match preference.color_space {
        ColorSpace::Srgb => ColorSpace::Srgb,
        ColorSpace::Linear => {
            reasons.push("color-space-not-supported-by-the-presenter");
            ColorSpace::Srgb
        }
    };
    let alpha = match preference.alpha {
        AlphaMode::Opaque => AlphaMode::Opaque,
        AlphaMode::Premultiplied => {
            reasons.push("alpha-needs-a-transparent-host-window");
            AlphaMode::Opaque
        }
    };
    let sample_count = if preference.sample_count == 1 {
        1
    } else {
        reasons.push("msaa-not-implemented");
        1
    };
    (
        TargetCapabilities {
            format: platform_format,
            color_space,
            alpha,
            sample_count,
            max_size,
            copy_source: true,
        },
        reasons,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_preferences_are_granted_without_downgrades() {
        let (capabilities, reasons) = resolve(
            TargetPreference::default(),
            8192,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        assert!(reasons.is_empty(), "{reasons:?}");
        assert_eq!(capabilities.sample_count, 1);
        assert!(capabilities.copy_source);
        assert_eq!(capabilities.color_space, ColorSpace::Srgb);
        assert_eq!(capabilities.alpha, AlphaMode::Opaque);
        assert_eq!(capabilities.format, wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!(capabilities.max_size, 8192);
    }

    #[test]
    fn msaa_requests_are_downgraded_with_a_reason() {
        let (capabilities, reasons) = resolve(
            TargetPreference {
                sample_count: 4,
                ..Default::default()
            },
            8192,
            wgpu::TextureFormat::Bgra8Unorm,
        );
        assert_eq!(capabilities.sample_count, 1);
        assert_eq!(reasons, ["msaa-not-implemented"]);
    }

    #[test]
    fn alpha_and_color_space_downgrades_report_in_a_stable_order() {
        let (capabilities, reasons) = resolve(
            TargetPreference {
                color_space: ColorSpace::Linear,
                alpha: AlphaMode::Premultiplied,
                ..Default::default()
            },
            8192,
            wgpu::TextureFormat::Rgba8Unorm,
        );
        assert_eq!(capabilities.color_space, ColorSpace::Srgb);
        assert_eq!(capabilities.alpha, AlphaMode::Opaque);
        assert_eq!(
            reasons,
            [
                "color-space-not-supported-by-the-presenter",
                "alpha-needs-a-transparent-host-window",
            ]
        );
    }
}
