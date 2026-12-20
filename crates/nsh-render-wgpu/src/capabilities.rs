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

use nsh_render_core::FrameFormat;
use serde_json::{Value as JsonValue, json};

// The colour and alpha vocabulary is the display half of the contract, so
// it lives in `nsh-render-core` next to `PresentMode`; this module re-exports
// it, and the negotiation types below stay the backend's.
pub use nsh_render_core::{AlphaMode, ColorSpace};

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
    /// Whether the final target can be copied out. The platform supports
    /// it, but a pool only asks for `COPY_SRC` when its presenter actually
    /// copies: the CPU-readback presenter copies every frame, while the
    /// IOSurface and shared-texture presenters copy nothing and do not
    /// request it. Picking reads the scene renderer's own R32Uint id
    /// target (created only for a frame that owes a pick), not this
    /// target.
    pub copy_source: bool,
}

impl TargetCapabilities {
    /// The capabilities as camelCase JSON, for the `targetChanged` event
    /// and logs.
    pub fn json(&self) -> JsonValue {
        json!({
            "format": format_label(self.format),
            "colorSpace": self.color_space.label(),
            "alpha": self.alpha.label(),
            "sampleCount": self.sample_count,
            "maxSize": self.max_size,
            "copySource": self.copy_source,
        })
    }
}

/// The platform's presentation format for an SDR target.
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

/// The wgpu texture format a contract frame format names, if any.
pub(crate) fn texture_format_for(format: FrameFormat) -> Option<wgpu::TextureFormat> {
    match format {
        FrameFormat::Rgba8 => Some(wgpu::TextureFormat::Rgba8Unorm),
        FrameFormat::Bgra8 => Some(wgpu::TextureFormat::Bgra8Unorm),
        FrameFormat::Rgba16Float => Some(HDR_FORMAT),
        _ => None,
    }
}

/// The format an HDR target uses when the platform and adapter grant it.
pub(crate) const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// The wire label of a granted target format.
fn format_label(format: wgpu::TextureFormat) -> &'static str {
    match format {
        wgpu::TextureFormat::Bgra8Unorm => "bgra8",
        wgpu::TextureFormat::Rgba16Float => "rgba16f",
        _ => "rgba8",
    }
}

/// What the device behind a domain can actually render: probed from the
/// adapter, plus the platform presenter's own HDR support.
///
/// The domain resolves its granted capabilities from this before a device
/// exists with a conservative preference, then re-resolves with the real
/// answer when the adapter is created. Every gap is still reported as a
/// downgrade — a request is never silently substituted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TargetSupport {
    /// The adapter can render an HDR (`Rgba16Float`) target and the
    /// platform's presenter can show it.
    pub(crate) hdr: bool,
    /// The highest sample count the SDR presentation format can resolve.
    pub(crate) platform_samples: u32,
    /// The highest sample count the HDR format can resolve.
    pub(crate) hdr_samples: u32,
    /// Whether the adapter can render a BGRA8 target (probed on Linux for
    /// displays that only advertise ARGB8888/XRGB8888).
    pub(crate) bgra_renderable: bool,
    /// The highest sample count the BGRA8 format can resolve.
    pub(crate) bgra_samples: u32,
}

impl TargetSupport {
    /// What the platform's presenters declare before an adapter is known:
    /// HDR where the presenter carries it, and the sample counts WebGPU
    /// guarantees for ordinary render targets.
    pub(crate) fn platform() -> Self {
        let hdr = cfg!(any(target_vendor = "apple", target_os = "windows"));
        Self {
            hdr,
            platform_samples: 4,
            hdr_samples: 4,
            bgra_renderable: false,
            bgra_samples: 1,
        }
    }

    /// Probes the adapter for the formats this backend renders.
    pub(crate) fn probe(adapter: &wgpu::Adapter) -> Self {
        let platform = adapter.get_texture_format_features(platform_format());
        let hdr = adapter.get_texture_format_features(HDR_FORMAT);
        let bgra = adapter.get_texture_format_features(wgpu::TextureFormat::Bgra8Unorm);
        Self {
            hdr: cfg!(any(target_vendor = "apple", target_os = "windows"))
                && hdr
                    .allowed_usages
                    .contains(wgpu::TextureUsages::RENDER_ATTACHMENT),
            platform_samples: resolvable_samples(&platform),
            hdr_samples: resolvable_samples(&hdr),
            #[cfg(target_os = "linux")]
            bgra_renderable: bgra
                .allowed_usages
                .contains(wgpu::TextureUsages::RENDER_ATTACHMENT),
            #[cfg(not(target_os = "linux"))]
            bgra_renderable: false,
            #[cfg(target_os = "linux")]
            bgra_samples: resolvable_samples(&bgra),
            #[cfg(not(target_os = "linux"))]
            bgra_samples: {
                let _ = &bgra;
                1
            },
        }
    }

    /// The SDR target format and its highest resolvable sample count for a
    /// preferred SDR format.
    fn sdr(self, preferred: Option<FrameFormat>) -> (wgpu::TextureFormat, u32) {
        #[cfg(target_os = "linux")]
        if preferred == Some(FrameFormat::Bgra8) && self.bgra_renderable {
            return (wgpu::TextureFormat::Bgra8Unorm, self.bgra_samples);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = preferred;
        (platform_format(), self.platform_samples)
    }
}

/// The highest sample count a format can render and resolve, or 1 when it
/// cannot be a multisampled render target.
fn resolvable_samples(features: &wgpu::TextureFormatFeatures) -> u32 {
    let multisample = features
        .allowed_usages
        .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        && features
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE);
    if !multisample {
        return 1;
    }
    [16, 8, 4, 2]
        .into_iter()
        .find(|&count| features.flags.sample_count_supported(count))
        .unwrap_or(1)
}

/// Resolves `preference` against what the platform and adapter grant, with
/// the reason for every downgrade. Reasons are in a stable order — color
/// space, alpha, sample count — so tests and logs can rely on it.
///
/// HDR is granted when both the presenter and the adapter carry an
/// extended-linear-sRGB half-float target; premultiplied alpha is granted
/// on every presenter; a requested sample count is granted only when the
/// selected format can render and resolve it.
pub(crate) fn resolve(
    preference: TargetPreference,
    max_size: u32,
    support: TargetSupport,
    preferred_sdr: Option<FrameFormat>,
) -> (TargetCapabilities, Vec<&'static str>) {
    let mut reasons = Vec::new();
    let (sdr_format, sdr_samples) = support.sdr(preferred_sdr);
    let (color_space, format, format_samples) = match preference.color_space {
        ColorSpace::Srgb => (ColorSpace::Srgb, sdr_format, sdr_samples),
        ColorSpace::Hdr if support.hdr => (ColorSpace::Hdr, HDR_FORMAT, support.hdr_samples),
        // An HDR request the platform cannot carry, and any space this
        // build does not know, fall back to SDR.
        _ => {
            reasons.push("color-space-not-supported-by-the-presenter");
            (ColorSpace::Srgb, sdr_format, sdr_samples)
        }
    };
    let alpha = match preference.alpha {
        AlphaMode::Opaque | AlphaMode::Premultiplied => preference.alpha,
        // A mode this build does not know: opaque is the safe default.
        _ => {
            reasons.push("alpha-mode-not-supported-by-the-presenter");
            AlphaMode::Opaque
        }
    };
    let sample_count = if preference.sample_count <= 1 {
        1
    } else if preference.sample_count.is_power_of_two() && preference.sample_count <= format_samples
    {
        preference.sample_count
    } else {
        reasons.push("msaa-sample-count-not-supported");
        1
    };
    (
        TargetCapabilities {
            format,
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
mod tests;
