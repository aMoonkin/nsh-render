use std::sync::Arc;

use super::*;

#[test]
fn frame_kinds_combine_and_answer_membership() {
    let kinds = FrameKinds::IOSURFACE.union(FrameKinds::READBACK);
    assert!(kinds.contains(FrameKinds::IOSURFACE));
    assert!(kinds.contains(FrameKinds::READBACK));
    assert!(!kinds.contains(FrameKinds::SHARED_TEXTURE));
    assert!(!kinds.is_empty());
    assert!(FrameKinds::empty().is_empty());
}

#[test]
fn the_preferred_kind_is_zero_copy_when_one_is_offered() {
    assert_eq!(
        FrameKinds::IOSURFACE
            .union(FrameKinds::READBACK)
            .preferred(),
        PresentMode::IoSurface
    );
    assert_eq!(
        FrameKinds::SHARED_TEXTURE
            .union(FrameKinds::READBACK)
            .preferred(),
        PresentMode::SharedTexture
    );
    assert_eq!(
        FrameKinds::DMA_BUF.union(FrameKinds::READBACK).preferred(),
        PresentMode::DmaBuf
    );
    assert_eq!(
        FrameKinds::WEBGPU_CANVAS
            .union(FrameKinds::READBACK)
            .preferred(),
        PresentMode::WebGpuCanvas
    );
    assert_eq!(FrameKinds::READBACK.preferred(), PresentMode::Readback);
}

#[test]
fn capabilities_declare_exactly_what_the_source_produces() {
    let capabilities = SourceCapabilities::new(
        FrameKinds::SHARED_TEXTURE,
        PresentMode::SharedTexture,
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
    );
    assert_eq!(capabilities.kinds, FrameKinds::SHARED_TEXTURE);
    assert!(!capabilities.kinds.contains(FrameKinds::READBACK));
    let portable = SourceCapabilities::default();
    assert_eq!(portable.kinds, FrameKinds::READBACK);
    assert_eq!(portable.preferred, PresentMode::Readback);
    assert_eq!(portable.format, FrameFormat::Rgba8);
    assert_eq!(portable.color_space, ColorSpace::Srgb);
    assert_eq!(portable.alpha, crate::AlphaMode::Opaque);
}

#[test]
fn the_standard_platforms_have_capability_constructors() {
    let readback = SourceCapabilities::readback();
    assert_eq!(readback, SourceCapabilities::default());
    assert_eq!(readback.kinds, FrameKinds::READBACK);

    let iosurface = SourceCapabilities::iosurface();
    assert_eq!(iosurface.kinds, FrameKinds::IOSURFACE);
    assert_eq!(iosurface.preferred, PresentMode::IoSurface);
    assert_eq!(iosurface.format, FrameFormat::Bgra8);
    assert_eq!(iosurface.color_space, ColorSpace::Srgb);

    let shared_texture = SourceCapabilities::shared_texture();
    assert_eq!(shared_texture.kinds, FrameKinds::SHARED_TEXTURE);
    assert_eq!(shared_texture.preferred, PresentMode::SharedTexture);
    assert_eq!(shared_texture.format, FrameFormat::Rgba8);
    assert_eq!(shared_texture.color_space, ColorSpace::Srgb);

    let dmabuf = SourceCapabilities::dma_buf();
    assert_eq!(
        dmabuf.kinds,
        FrameKinds::DMA_BUF.union(FrameKinds::READBACK),
        "a DMA-BUF source keeps the portable readback fallback"
    );
    assert_eq!(dmabuf.preferred, PresentMode::DmaBuf);
    assert_eq!(dmabuf.format, FrameFormat::Rgba8);
    assert_eq!(dmabuf.color_space, ColorSpace::Srgb);

    let canvas = SourceCapabilities::webgpu_canvas();
    assert_eq!(
        canvas.kinds,
        FrameKinds::WEBGPU_CANVAS.union(FrameKinds::READBACK),
        "a canvas source keeps the stage 1 readback fallback"
    );
    assert_eq!(canvas.preferred, PresentMode::WebGpuCanvas);
    assert_eq!(canvas.format, FrameFormat::Rgba8);
    assert_eq!(canvas.color_space, ColorSpace::Srgb);
}

#[test]
fn the_with_modifiers_carry_deviations_from_a_standard() {
    let capabilities = SourceCapabilities::readback()
        .with_format(FrameFormat::Rgba16Float)
        .with_color_space(ColorSpace::Hdr)
        .with_alpha(crate::AlphaMode::Premultiplied);
    assert_eq!(capabilities.kinds, FrameKinds::READBACK);
    assert_eq!(capabilities.preferred, PresentMode::Readback);
    assert_eq!(capabilities.format, FrameFormat::Rgba16Float);
    assert_eq!(capabilities.color_space, ColorSpace::Hdr);
    assert_eq!(capabilities.alpha, crate::AlphaMode::Premultiplied);
}

/// A bare pushing source needs none of the scene layer: the defaults
/// answer the host's domain queries, and `id` comes from the process-wide
/// counter.
#[test]
fn a_bare_source_gets_the_contracts_defaults() {
    struct Bare;
    impl Renderer for Bare {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::default()
        }
        fn clock(&self) -> FrameClock {
            FrameClock::Pushing
        }
        fn attach(&self, _view: ViewBinding) -> AttachedView {
            unreachable!("the test never attaches")
        }
    }
    let source = Bare;
    // A pushing source is never ticked, and the defaults are inert.
    source.tick(0.0, 0.0);
    assert_eq!(source.max_frame_rate(), None);
    assert_eq!(source.add_frame_rate_listener(Arc::new(|| {})), 0);
    source.remove_frame_rate_listener(0);
    // A source of unknown demand keeps ticking; the wake hooks are inert.
    assert!(source.needs_tick());
    assert_eq!(source.add_wake_listener(Arc::new(|| {})), 0);
    source.remove_wake_listener(0);
    // Nothing else reports for a bare source, so the host does.
    assert!(!source.reports_frame_stats());
    assert_eq!(source.update_capacity(), DEFAULT_UPDATE_CAPACITY);
    assert!(!source.force_device_lost());
    // The diagnostics label is a process-wide counter, unique per call.
    assert_ne!(source.id(), source.id());
}
