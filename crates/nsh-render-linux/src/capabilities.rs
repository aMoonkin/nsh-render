//! GTK/GSK presentation capability checks for Linux DMA-BUF frames.
//!
//! GTK can only import a DMA-BUF into a `GdkDmabufTexture` when its display
//! advertises the fourcc/modifier pair and its GSK renderer draws textures
//! itself (the Cairo and Broadway renderers cannot composite DMA-BUFs).

use nsh_platform_linux::gtk4::{self as gtk, gdk, prelude::*};
use nsh_render_core::{AlphaMode, FrameFormat};

/// DRM fourcc for the little-endian `B,G,R,A` byte layout
/// (`DRM_FORMAT_ARGB8888`).
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;
/// DRM fourcc for the little-endian `R,G,B,A` byte layout
/// (`DRM_FORMAT_ABGR8888`).
const DRM_FORMAT_ABGR8888: u32 = 0x3432_4241;
/// DRM fourcc for the little-endian `B,G,R,X` byte layout
/// (`DRM_FORMAT_XRGB8888`), with the unused alpha byte ignored.
const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;
/// DRM fourcc for the little-endian `R,G,B,X` byte layout
/// (`DRM_FORMAT_XBGR8888`), with the unused alpha byte ignored.
const DRM_FORMAT_XBGR8888: u32 = 0x3432_4258;
/// The DRM sentinel meaning no valid modifier (`DRM_FORMAT_MOD_INVALID`).
pub(crate) const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// The DRM fourcc for a presented frame format, or `None` when the format
/// has no supported DMA-BUF layout (HDR `Rgba16Float`).
pub(crate) fn fourcc_for_format(format: FrameFormat) -> Option<u32> {
    match format {
        FrameFormat::Bgra8 => Some(DRM_FORMAT_ARGB8888),
        FrameFormat::Rgba8 => Some(DRM_FORMAT_ABGR8888),
        _ => None,
    }
}

/// The alpha-ignoring DRM fourcc for an opaque frame of `format`, preferred
/// when the display advertises it.
pub(crate) fn opaque_fourcc_for_format(format: FrameFormat) -> Option<u32> {
    match format {
        FrameFormat::Bgra8 => Some(DRM_FORMAT_XRGB8888),
        FrameFormat::Rgba8 => Some(DRM_FORMAT_XBGR8888),
        _ => None,
    }
}

/// Whether GTK's active GSK renderer can composite a DMA-BUF texture.
///
/// A widget that is not realized yet (no native, or no renderer) is
/// [`RendererSupport::Unrealized`]: the host skips the frame without
/// declaring DMA-BUF unsupported. A realized Cairo or Broadway renderer is
/// [`RendererSupport::Unsupported`] and triggers the presenter's fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RendererSupport {
    Supported,
    Unrealized,
    Unsupported,
}

pub(crate) fn renderer_dmabuf_support(widget: &impl IsA<gtk::Widget>) -> RendererSupport {
    let Some(native) = widget.native() else {
        return RendererSupport::Unrealized;
    };
    let Some(renderer) = native.renderer() else {
        return RendererSupport::Unrealized;
    };
    let name = renderer.type_().name();
    if name != "GskCairoRenderer" && name != "GskBroadwayRenderer" {
        RendererSupport::Supported
    } else {
        RendererSupport::Unsupported
    }
}

/// Whether GDK reports `fourcc` with `modifier` as a DMA-BUF format the
/// display can import.
pub(crate) fn dmabuf_format_supported(display: &gdk::Display, fourcc: u32, modifier: u64) -> bool {
    display.dmabuf_formats().contains(fourcc, modifier)
}

/// The `(fourcc, modifier)` pairs the display advertises, in display order.
fn advertised_formats(display: &gdk::Display) -> Vec<(u32, u64)> {
    let formats = display.dmabuf_formats();
    (0..formats.n_formats())
        .map(|index| formats.format(index))
        .collect()
}

/// The fourccs that represent `format` for `alpha`.
fn matching_fourccs(format: FrameFormat, alpha: AlphaMode) -> [Option<u32>; 2] {
    let primary = fourcc_for_format(format);
    let opaque = (alpha == AlphaMode::Opaque)
        .then(|| opaque_fourcc_for_format(format))
        .flatten();
    [primary, opaque]
}

/// Whether any advertised pair matches `format` for `alpha`.
fn format_advertised(advertised: &[(u32, u64)], format: FrameFormat, alpha: AlphaMode) -> bool {
    let [primary, opaque] = matching_fourccs(format, alpha);
    advertised.iter().any(|(fourcc, modifier)| {
        *modifier != DRM_FORMAT_MOD_INVALID
            && (Some(*fourcc) == primary || (opaque.is_some() && Some(*fourcc) == opaque))
    })
}

/// Chooses the format to export to the display: RGBA8 when supported, else
/// BGRA8, else none.
fn preferred_format_from(advertised: &[(u32, u64)], alpha: AlphaMode) -> Option<FrameFormat> {
    [FrameFormat::Rgba8, FrameFormat::Bgra8]
        .into_iter()
        .find(|format| format_advertised(advertised, *format, alpha))
}

/// Collects the display-advertised modifiers for `format`/`alpha`,
/// deduplicated in display order (keeping `DRM_FORMAT_MOD_LINEAR` when it is
/// present) and omitting `DRM_FORMAT_MOD_INVALID`, which is a sentinel GTK
/// can report but allocators and Vulkan reject.
fn modifiers_from(advertised: &[(u32, u64)], format: FrameFormat, alpha: AlphaMode) -> Vec<u64> {
    let [primary, opaque] = matching_fourccs(format, alpha);
    let mut modifiers = Vec::new();
    for (fourcc, modifier) in advertised {
        if (Some(*fourcc) == primary || (opaque.is_some() && Some(*fourcc) == opaque))
            && *modifier != DRM_FORMAT_MOD_INVALID
            && !modifiers.contains(modifier)
        {
            modifiers.push(*modifier);
        }
    }
    modifiers
}

/// The DRM fourcc to allocate for `format`/`alpha`: the opaque fourcc when
/// the frame is opaque and the display advertises only the opaque variant,
/// otherwise the alpha-bearing fourcc.
pub(crate) fn preferred_fourcc_for_format(
    display: &gdk::Display,
    format: FrameFormat,
    alpha: AlphaMode,
) -> Option<u32> {
    let primary = fourcc_for_format(format)?;
    let advertised: Vec<(u32, u64)> = advertised_formats(display)
        .into_iter()
        .filter(|(_, modifier)| *modifier != DRM_FORMAT_MOD_INVALID)
        .collect();
    let primary_ok = advertised.iter().any(|(fourcc, _)| *fourcc == primary);
    let opaque = (alpha == AlphaMode::Opaque)
        .then(|| opaque_fourcc_for_format(format))
        .flatten();
    let opaque_ok =
        opaque.is_some_and(|opaque| advertised.iter().any(|(fourcc, _)| *fourcc == opaque));
    if alpha == AlphaMode::Opaque && opaque_ok && !primary_ok {
        return opaque;
    }
    (primary_ok || opaque_ok).then_some(primary)
}

/// The preferred SDR DMA-BUF format the display can import for `alpha`.
///
/// `Rgba8` is preferred when advertised; otherwise `Bgra8`; otherwise `None`.
pub(crate) fn preferred_dmabuf_format(
    display: &gdk::Display,
    alpha: AlphaMode,
) -> Option<FrameFormat> {
    preferred_format_from(&advertised_formats(display), alpha)
}

/// The DRM format modifiers the display advertises for `format` and `alpha`,
/// deduplicated in display order.
pub(crate) fn supported_dmabuf_modifiers(
    display: &gdk::Display,
    format: FrameFormat,
    alpha: AlphaMode,
) -> Vec<u64> {
    modifiers_from(&advertised_formats(display), format, alpha)
}

/// Whether the display advertises any modifier for `format` and `alpha`.
pub(crate) fn display_supports_dmabuf_format(
    display: &gdk::Display,
    format: FrameFormat,
    alpha: AlphaMode,
) -> bool {
    format_advertised(&advertised_formats(display), format, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourccs_match_the_drm_byte_layouts() {
        assert_eq!(
            fourcc_for_format(FrameFormat::Bgra8),
            Some(DRM_FORMAT_ARGB8888)
        );
        assert_eq!(
            fourcc_for_format(FrameFormat::Rgba8),
            Some(DRM_FORMAT_ABGR8888)
        );
        assert_eq!(fourcc_for_format(FrameFormat::Rgba16Float), None);
        assert_eq!(
            opaque_fourcc_for_format(FrameFormat::Bgra8),
            Some(DRM_FORMAT_XRGB8888)
        );
        assert_eq!(
            opaque_fourcc_for_format(FrameFormat::Rgba8),
            Some(DRM_FORMAT_XBGR8888)
        );
        assert_eq!(opaque_fourcc_for_format(FrameFormat::Rgba16Float), None);
    }

    #[test]
    fn the_preferred_format_prefers_rgba8_then_falls_back_to_bgra8() {
        let rgba = [(DRM_FORMAT_ABGR8888, 0)];
        assert_eq!(
            preferred_format_from(&rgba, AlphaMode::Opaque),
            Some(FrameFormat::Rgba8)
        );
        let bgra = [(DRM_FORMAT_ARGB8888, 0)];
        assert_eq!(
            preferred_format_from(&bgra, AlphaMode::Opaque),
            Some(FrameFormat::Bgra8)
        );
        let both = [(DRM_FORMAT_ARGB8888, 0), (DRM_FORMAT_ABGR8888, 0)];
        assert_eq!(
            preferred_format_from(&both, AlphaMode::Opaque),
            Some(FrameFormat::Rgba8)
        );
        assert_eq!(preferred_format_from(&[], AlphaMode::Opaque), None);
    }

    #[test]
    fn opaque_formats_accept_opaque_fourccs_but_premultiplied_does_not() {
        let opaque_rgba = [(DRM_FORMAT_XBGR8888, 0)];
        assert_eq!(
            preferred_format_from(&opaque_rgba, AlphaMode::Opaque),
            Some(FrameFormat::Rgba8)
        );
        assert_eq!(
            preferred_format_from(&opaque_rgba, AlphaMode::Premultiplied),
            None
        );
        let opaque_bgra = [(DRM_FORMAT_XRGB8888, 0)];
        assert_eq!(
            preferred_format_from(&opaque_bgra, AlphaMode::Opaque),
            Some(FrameFormat::Bgra8)
        );
        assert_eq!(
            preferred_format_from(&opaque_bgra, AlphaMode::Premultiplied),
            None
        );
    }

    #[test]
    fn an_invalid_only_format_is_not_advertised() {
        let invalid = [(DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_INVALID)];
        assert_eq!(
            preferred_format_from(&invalid, AlphaMode::Opaque),
            None,
            "an INVALID-only modifier does not advertise the format"
        );
        assert!(!format_advertised(
            &invalid,
            FrameFormat::Rgba8,
            AlphaMode::Opaque
        ));
        let mixed = [
            (DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_INVALID),
            (DRM_FORMAT_ABGR8888, 0),
        ];
        assert_eq!(
            preferred_format_from(&mixed, AlphaMode::Opaque),
            Some(FrameFormat::Rgba8)
        );
    }

    #[test]
    fn modifiers_are_filtered_deduplicated_and_keep_linear() {
        let advertised = [
            (DRM_FORMAT_ABGR8888, 0),
            (DRM_FORMAT_ABGR8888, 0x1000),
            (DRM_FORMAT_XBGR8888, 0x2000),
            (DRM_FORMAT_ABGR8888, 0x1000),
            (DRM_FORMAT_ABGR8888, DRM_FORMAT_MOD_INVALID),
            (DRM_FORMAT_ARGB8888, 0x3000),
        ];
        assert_eq!(
            modifiers_from(&advertised, FrameFormat::Rgba8, AlphaMode::Opaque),
            vec![0, 0x1000, 0x2000]
        );
        assert_eq!(
            modifiers_from(&advertised, FrameFormat::Rgba8, AlphaMode::Premultiplied),
            vec![0, 0x1000]
        );
        assert_eq!(
            modifiers_from(&advertised, FrameFormat::Bgra8, AlphaMode::Opaque),
            vec![0x3000]
        );
        assert!(modifiers_from(&[], FrameFormat::Rgba8, AlphaMode::Opaque).is_empty());
    }
}
