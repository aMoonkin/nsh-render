use nsh_render_core::FrameFormat;

use super::*;

/// The support of a device that can render every requested feature.
fn capable() -> TargetSupport {
    TargetSupport {
        hdr: true,
        platform_samples: 8,
        hdr_samples: 8,
        bgra_renderable: true,
        bgra_samples: 8,
    }
}

/// The support of an SDR-only device with no multisampling.
fn plain() -> TargetSupport {
    TargetSupport {
        hdr: false,
        platform_samples: 1,
        hdr_samples: 1,
        bgra_renderable: false,
        bgra_samples: 1,
    }
}

#[test]
fn default_preferences_are_granted_without_downgrades() {
    let (capabilities, reasons) = resolve(
        TargetPreference::default(),
        8192,
        TargetSupport::platform(),
        None,
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.sample_count, 1);
    assert!(capabilities.copy_source);
    assert_eq!(capabilities.color_space, ColorSpace::Srgb);
    assert_eq!(capabilities.alpha, AlphaMode::Opaque);
    assert_eq!(capabilities.format, platform_format());
    assert_eq!(capabilities.max_size, 8192);
}

#[test]
fn a_supported_sample_count_is_granted() {
    let (capabilities, reasons) = resolve(
        TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        8192,
        capable(),
        None,
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.sample_count, 4);
}

#[test]
fn an_unsupported_sample_count_downgrades_to_one_with_a_reason() {
    let (capabilities, reasons) = resolve(
        TargetPreference {
            sample_count: 8,
            ..Default::default()
        },
        8192,
        TargetSupport {
            platform_samples: 4,
            ..capable()
        },
        None,
    );
    assert_eq!(capabilities.sample_count, 1);
    assert_eq!(reasons, ["msaa-sample-count-not-supported"]);
}

#[test]
fn a_count_that_is_not_a_valid_sample_count_is_downgraded() {
    let (capabilities, reasons) = resolve(
        TargetPreference {
            sample_count: 3,
            ..Default::default()
        },
        8192,
        capable(),
        None,
    );
    assert_eq!(capabilities.sample_count, 1);
    assert_eq!(reasons, ["msaa-sample-count-not-supported"]);
}

#[test]
fn hdr_is_granted_only_when_the_adapter_and_presenter_carry_it() {
    let (granted, reasons) = resolve(
        TargetPreference {
            color_space: ColorSpace::Hdr,
            ..Default::default()
        },
        8192,
        capable(),
        None,
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(granted.color_space, ColorSpace::Hdr);
    assert_eq!(granted.format, HDR_FORMAT);

    let (downgraded, reasons) = resolve(
        TargetPreference {
            color_space: ColorSpace::Hdr,
            ..Default::default()
        },
        8192,
        plain(),
        None,
    );
    assert_eq!(downgraded.color_space, ColorSpace::Srgb);
    assert_eq!(downgraded.format, platform_format());
    assert_eq!(reasons, ["color-space-not-supported-by-the-presenter"]);
}

#[test]
fn premultiplied_alpha_is_granted_on_every_presenter() {
    let (capabilities, reasons) = resolve(
        TargetPreference {
            alpha: AlphaMode::Premultiplied,
            ..Default::default()
        },
        8192,
        plain(),
        None,
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.alpha, AlphaMode::Premultiplied);
}

#[test]
fn downgrades_report_in_a_stable_order() {
    let (capabilities, reasons) = resolve(
        TargetPreference {
            color_space: ColorSpace::Linear,
            sample_count: 8,
            ..Default::default()
        },
        8192,
        TargetSupport {
            platform_samples: 4,
            ..plain()
        },
        None,
    );
    assert_eq!(capabilities.color_space, ColorSpace::Srgb);
    assert_eq!(capabilities.sample_count, 1);
    assert_eq!(
        reasons,
        [
            "color-space-not-supported-by-the-presenter",
            "msaa-sample-count-not-supported",
        ]
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_preferred_bgra_sdr_format_resolves_with_bgra_msaa_support() {
    let support = capable();
    let (capabilities, reasons) = resolve(
        TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        8192,
        support,
        Some(FrameFormat::Bgra8),
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.format, wgpu::TextureFormat::Bgra8Unorm);
    assert_eq!(capabilities.sample_count, 4);

    // A device whose BGRA8 format cannot resolve MSAA falls back to the
    // platform SDR format and downgrades the sample count.
    let (capabilities, reasons) = resolve(
        TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        8192,
        TargetSupport {
            bgra_renderable: true,
            bgra_samples: 1,
            ..support
        },
        Some(FrameFormat::Bgra8),
    );
    assert_eq!(capabilities.format, wgpu::TextureFormat::Bgra8Unorm);
    assert_eq!(capabilities.sample_count, 1);
    assert_eq!(reasons, ["msaa-sample-count-not-supported"]);

    // A preferred BGRA8 the adapter cannot render keeps the platform SDR
    // format instead.
    let (capabilities, reasons) = resolve(
        TargetPreference::default(),
        8192,
        TargetSupport {
            bgra_renderable: false,
            ..support
        },
        Some(FrameFormat::Bgra8),
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.format, platform_format());
}

#[cfg(target_os = "linux")]
#[test]
fn a_preferred_rgba_sdr_format_stays_rgba8() {
    let (capabilities, reasons) = resolve(
        TargetPreference::default(),
        8192,
        capable(),
        Some(FrameFormat::Rgba8),
    );
    assert!(reasons.is_empty(), "{reasons:?}");
    assert_eq!(capabilities.format, wgpu::TextureFormat::Rgba8Unorm);
}

#[test]
fn the_format_labels_the_wire_uses() {
    assert_eq!(FrameFormat::Rgba8.label(), "rgba8");
    assert_eq!(FrameFormat::Bgra8.label(), "bgra8");
    assert_eq!(FrameFormat::Rgba16Float.label(), "rgba16f");
    assert_eq!(FrameFormat::Rgba16Float.bytes_per_texel(), 8);
}
