//! PNG capture for the iOS presenter: the shared IOSurface capture plus a
//! UIKit layer-tree capture through a Core Graphics bitmap context.
//!
//! A zero-copy frame's IOSurface is captured directly from the shared
//! `nsh-render-apple` implementation while the present call keeps it alive,
//! so the captured pixels are exactly the frame that was shown and no CPU
//! copy of a normal frame is ever made. The `NSH_RENDER_CAPTURE` dump and the
//! fallback for a non-surface frame render the view's own layer tree with
//! `CALayer.renderInContext:` into a premultiplied RGBA bitmap context.

use nsh_render_core::{AlphaMode, RenderError};
use objc2_core_foundation::CGFloat;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};
use objc2_ui_kit::{UITraitEnvironment, UIView};

#[cfg(test)]
pub(crate) use nsh_render_apple::capture::{CapturedPng, png_from_surface};
pub(crate) use nsh_render_apple::capture::{apply_alpha_mode, capture_frame, encode_png};

/// Renders the view's layer tree to a PNG at the view's effective scale.
///
/// The bitmap is `bounds × contentsScale` pixels, premultiplied sRGB RGBA
/// (the format Core Graphics and Core Animation both use natively). UIKit's
/// layer coordinates are y-down while a bitmap context is y-up, so the
/// context's CTM is flipped before rendering, giving a top-row-first image.
/// The caller's alpha mode normalizes the result like the frame capture:
/// premultiplied pixels are un-premultiplied (PNG carries straight alpha) and
/// an opaque target forces every alpha byte to 255.
pub(crate) fn capture_window(view: &UIView, alpha: AlphaMode) -> Result<Vec<u8>, RenderError> {
    let bounds = view.bounds();
    let logical_width = bounds.size.width;
    let logical_height = bounds.size.height;
    if !logical_width.is_finite()
        || !logical_height.is_finite()
        || logical_width <= 0.0
        || logical_height <= 0.0
    {
        return Err(RenderError::invalid(
            "capture: the render view has no extent",
        ));
    }
    let layer = view.layer();
    let mut scale = layer.contentsScale();
    if !scale.is_finite() || scale <= 0.0 {
        // SAFETY: plain trait getters on the main thread, which owns the
        // view and its trait collection.
        let trait_scale = unsafe { view.traitCollection().displayScale() };
        scale = if trait_scale.is_finite() && trait_scale > 0.0 {
            trait_scale
        } else {
            1.0
        };
    }
    let pixel_width = (logical_width * scale).round().max(1.0);
    let pixel_height = (logical_height * scale).round().max(1.0);
    if pixel_width > f64::from(u32::MAX) || pixel_height > f64::from(u32::MAX) {
        return Err(RenderError::invalid(
            "capture: the render view's capture extent is too large",
        ));
    }
    let width = pixel_width as usize;
    let height = pixel_height as usize;
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| RenderError::invalid("capture: the capture row overflows"))?;
    let len = row_bytes
        .checked_mul(height)
        .ok_or_else(|| RenderError::invalid("capture: the capture extent overflows"))?;
    let mut pixels = vec![0_u8; len];
    // SAFETY: `pixels` holds `width * 4 * height` bytes and outlives the
    // context; the layer is rendered on the main thread, which owns it.
    // `CGBitmapContextCreate` does not retain the external buffer, and the
    // context is released before this scope returns.
    unsafe {
        let Some(space) = CGColorSpace::with_name(Some(kCGColorSpaceSRGB)) else {
            return Err(RenderError::unavailable(
                "capture: cannot create the sRGB color space",
            ));
        };
        let Some(context) = CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width,
            height,
            8,
            row_bytes,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        ) else {
            return Err(RenderError::unavailable(
                "capture: cannot create the bitmap context",
            ));
        };
        // UIKit's layers draw y-down; flip the context so the bitmap's top
        // row is the layer's top edge, and shift away a non-zero bounds
        // origin.
        CGContext::translate_ctm(Some(&context), 0.0, pixel_height as CGFloat);
        CGContext::scale_ctm(Some(&context), scale, -scale);
        CGContext::translate_ctm(Some(&context), -bounds.origin.x, -bounds.origin.y);
        layer.renderInContext(&context);
    }
    apply_alpha_mode(&mut pixels, alpha);
    encode_png(pixel_width as u32, pixel_height as u32, &pixels)
}

#[cfg(test)]
mod tests {
    use objc2_ui_kit::UITraitCollection;

    use super::*;

    #[test]
    fn the_shared_capture_rejects_short_png_input() {
        let Err(error) = encode_png(1, 1, &[0; 3]) else {
            panic!("3 bytes is not 1x1 RGBA8");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
    }

    #[test]
    fn the_shared_capture_references_resolve_on_the_ios_target() {
        // The presenter's capture path uses all three shared helpers; naming
        // them here keeps the re-exports part of the compiled test surface
        // of the simulator/device builds.
        let _: unsafe fn(
            &nsh_render_core::SharedSurface,
            AlphaMode,
        ) -> Result<CapturedPng, RenderError> = png_from_surface;
        let _: unsafe fn(&nsh_render_core::Frame, AlphaMode) -> Result<CapturedPng, RenderError> =
            capture_frame;
        let _: fn(&mut [u8], AlphaMode) = apply_alpha_mode;
        let _: unsafe fn(&UITraitCollection) -> CGFloat = UITraitCollection::displayScale;
    }
}
