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
