//! PNG capture: the `NSH_RENDER_CAPTURE` window dump and the public
//! `capture` command.
//!
//! Two sources are used. A zero-copy frame's IOSurface is mapped and encoded
//! directly while the present call keeps it alive, so the captured pixels
//! are exactly the frame that was shown and no CPU copy of a normal frame
//! is ever made. AppKit's `bitmapImageRepForCachingDisplayInRect:` encodes
//! the view's own tree (the env-var dump and the fallback for a non-surface
//! frame).

use nsh_platform_macos::{
    objc2::runtime::AnyObject,
    objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRepPropertyKey, NSView},
    objc2_foundation::NSDictionary,
};
use nsh_render_core::{FrameFormat, RenderError, SharedSurface};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

use crate::view::NativeRenderView;

/// One captured frame: its extent and PNG bytes.
pub(crate) struct CapturedPng {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) png: Vec<u8>,
}

/// The `NSH_RENDER_CAPTURE` dump: the window's content, written to `path`.
pub(crate) fn capture_window(view: &NativeRenderView, path: &std::path::Path) {
    let Some(window) = view.window() else {
        log::warn!("capture requested before the render view had a window");
        return;
    };
    let Some(root) = window.contentView() else {
        log::warn!("capture requested before the window had content");
        return;
    };
    match capture_nsview(&root) {
        Some(captured) => match std::fs::write(path, &captured.png) {
            Ok(()) => log::info!("wrote AppKit capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        None => log::warn!("cannot encode the AppKit capture as PNG"),
    }
}

/// Encodes one presented frame: the IOSurface's pixels when it carries one,
/// else the view's own AppKit tree.
pub(crate) fn capture_frame(frame: &nsh_render_core::Frame) -> Result<CapturedPng, RenderError> {
    match frame {
        nsh_render_core::Frame::Surface(surface) => png_from_surface(surface),
        #[cfg(any(target_arch = "wasm32", feature = "readback-frames"))]
        nsh_render_core::Frame::Readback(readback) => {
            let width = readback.size.width;
            let height = readback.size.height;
            let png = encode_png(width, height, &readback.pixels)?;
            Ok(CapturedPng { width, height, png })
        }
        _ => Err(RenderError::unavailable(
            "capture: this frame has no pixels to capture",
        )),
    }
}

/// Encodes an AppKit view's displayed contents as PNG.
pub(crate) fn capture_nsview(target: &NSView) -> Option<CapturedPng> {
    let bounds = target.bounds();
    let rep = target.bitmapImageRepForCachingDisplayInRect(bounds)?;
    target.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let properties = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
    // SAFETY: an empty property dictionary is valid for PNG encoding.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) }?;
    Some(CapturedPng {
        width: rep.pixelsWide() as u32,
        height: rep.pixelsHigh() as u32,
        png: data.to_vec(),
    })
}

/// Encodes the IOSurface behind one zero-copy frame as PNG.
///
/// The surface is locked read-only for the copy and unlocked before the
/// present call returns; the caller keeps it alive for the whole call.
fn png_from_surface(surface: &SharedSurface) -> Result<CapturedPng, RenderError> {
    let format = surface_format(surface);
    if format == FrameFormat::Rgba16Float {
        return Err(RenderError::unavailable(
            "capture of an HDR (rgba16f) surface is not implemented",
        ));
    }
    // SAFETY: the producer keeps the IOSurface alive for the present call
    // this capture runs inside; the reference is only read here.
    let surface = unsafe { &*surface.as_ptr().as_ptr().cast::<IOSurfaceRef>() };
    let width = surface.width();
    let height = surface.height();
    let stride = surface.bytes_per_row();
    let bytes_per_element = surface.bytes_per_element();
    if width == 0 || height == 0 || bytes_per_element != 4 {
        return Err(RenderError::invalid(format!(
            "capture: unsupported IOSurface layout ({width}x{height}, \
             {bytes_per_element} bytes per element)"
        )));
    }
    // SAFETY: the seed may be null and the surface is alive for this call.
    let locked = unsafe { surface.lock(IOSurfaceLockOptions::ReadOnly, std::ptr::null_mut()) };
    if locked != 0 {
        return Err(RenderError::invalid(format!(
            "capture: cannot lock the IOSurface ({locked})"
        )));
    }
    let row_bytes = width * 4;
    let mut rgba = Vec::with_capacity(row_bytes * height);
    // SAFETY: the read-only lock guarantees `base_address` covers
    // `bytes_per_row × height` bytes until the matching unlock.
    unsafe {
        let base = surface.base_address().as_ptr().cast::<u8>();
        for row in 0..height {
            let source = std::slice::from_raw_parts(base.add(row * stride), row_bytes);
            if format == FrameFormat::Bgra8 {
                for pixel in source.as_chunks::<4>().0 {
                    rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            } else {
                rgba.extend_from_slice(source);
            }
        }
        let _ = surface.unlock(IOSurfaceLockOptions::ReadOnly, std::ptr::null_mut());
    }
    let png = encode_png(width as u32, height as u32, &rgba)?;
    Ok(CapturedPng {
        width: width as u32,
        height: height as u32,
        png,
    })
}

/// The texel format the surface actually carries, from its pixel format;
/// the frame's declared format is the fallback.
fn surface_format(surface: &SharedSurface) -> FrameFormat {
    // SAFETY: the surface is alive for the present call.
    let surface = unsafe { &*surface.as_ptr().as_ptr().cast::<IOSurfaceRef>() };
    frame_format_for_pixel_format(surface.pixel_format())
}

/// The frame format an IOSurface pixel format (a FourCC) carries.
///
/// `'RGhA'` is the half-float RGBA HDR layout: recognizing it makes the
/// capture answer "unavailable" instead of reading it as 8-bit BGRA.
fn frame_format_for_pixel_format(pixel_format: u32) -> FrameFormat {
    match pixel_format {
        // 'RGBA'
        0x5247_4241 => FrameFormat::Rgba8,
        // 'BGRA'
        0x4247_5241 => FrameFormat::Bgra8,
        // 'RGhA': 16-bit float RGBA, the HDR target.
        0x5247_6841 => FrameFormat::Rgba16Float,
        _ => FrameFormat::Bgra8,
    }
}

/// Encodes tightly packed RGBA8 pixels as PNG.
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let expected = (width as usize) * (height as usize) * 4;
    if rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "capture: expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    let mut encoded = Vec::new();
    let mut encoder = png::Encoder::new(&mut encoded, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let write = (|| -> Result<(), png::EncodingError> {
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)
    })();
    write.map_err(|error| {
        RenderError::invalid(format!("cannot encode the capture as PNG: {error}"))
    })?;
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hdr_pixel_format_is_recognized() {
        assert_eq!(
            frame_format_for_pixel_format(0x5247_6841),
            FrameFormat::Rgba16Float,
            "'RGhA' is the half-float target"
        );
        assert_eq!(
            frame_format_for_pixel_format(0x5247_4241),
            FrameFormat::Rgba8
        );
        assert_eq!(
            frame_format_for_pixel_format(0x4247_5241),
            FrameFormat::Bgra8
        );
    }
}
