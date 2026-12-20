//! GTK/GSK presentation capability checks for Linux DMA-BUF frames.
//!
//! GTK can only import a DMA-BUF into a `GdkDmabufTexture` when its display
//! advertises the fourcc/modifier pair and its GSK renderer draws textures
//! itself (the Cairo and Broadway renderers cannot composite DMA-BUFs).

use nsh_platform_linux::gtk4::{self as gtk, gdk, prelude::*};
use nsh_render_core::FrameFormat;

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
}
