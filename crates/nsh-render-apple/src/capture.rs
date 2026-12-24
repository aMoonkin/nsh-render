//! PNG capture shared by the Apple presenters: the exact pixels of a
//! zero-copy IOSurface frame and the PNG encoder every capture path uses.
//!
//! A zero-copy frame's IOSurface is mapped and encoded directly while the
//! present call keeps it alive, so the captured pixels are exactly the frame
//! that was shown and no CPU copy of a normal frame is ever made. Each host
//! adds its own view-tree capture on top (AppKit's
//! `bitmapImageRepForCachingDisplayInRect:` or UIKit's `CGBitmapContext` +
//! `renderInContext:`).

use nsh_render_core::{Frame, FrameFormat, RenderError, SharedSurface};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

use crate::iosurface::frame_format_for_pixel_format;

/// One captured frame: its extent and PNG bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedPng {
    /// The captured image's width in pixels.
    pub width: u32,
    /// The captured image's height in pixels.
    pub height: u32,
    /// The encoded PNG file bytes.
    pub png: Vec<u8>,
}

/// Encodes one presented frame: the IOSurface's pixels when it carries one,
/// or a CPU-readback frame under the test-only `readback-frames` feature.
pub fn capture_frame(frame: &Frame) -> Result<CapturedPng, RenderError> {
    match frame {
        Frame::Surface(surface) => png_from_surface(surface),
        #[cfg(feature = "readback-frames")]
        Frame::Readback(readback) => {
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

/// Encodes the IOSurface behind one zero-copy frame as PNG.
///
/// The surface is locked read-only for the copy and unlocked before the
/// present call returns; the caller keeps it alive for the whole call.
pub fn png_from_surface(surface: &SharedSurface) -> Result<CapturedPng, RenderError> {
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

/// Encodes tightly packed RGBA8 pixels as PNG.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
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
    use nsh_render_core::PhysicalSize;

    use super::*;
    use crate::iosurface::{OwnedSurface, SurfaceLayout};

    fn decode_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().expect("a valid PNG header");
        let mut buffer = vec![0; reader.output_buffer_size().expect("a PNG buffer size")];
        let info = reader.next_frame(&mut buffer).expect("a PNG frame");
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        buffer.truncate(info.buffer_size());
        (info.width, info.height, buffer)
    }

    #[test]
    fn png_encoding_rejects_a_wrong_pixel_count() {
        let Err(error) = encode_png(2, 2, &[0; 15]) else {
            panic!("15 bytes is not 2x2 RGBA8");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
    }

    #[test]
    fn png_encoding_round_trips_rgba_pixels() {
        let size = PhysicalSize::new(2, 1);
        let rgba = [255, 0, 0, 255, 0, 0, 255, 255];
        let png = encode_png(size.width, size.height, &rgba).expect("an encoded PNG");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
        let (width, height, pixels) = decode_rgba(&png);
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels, rgba);
    }

    #[test]
    fn capturing_a_cpu_surface_swaps_bgra_back_to_rgba() {
        let size = PhysicalSize::new(2, 1);
        // The CPU helper stores BGRA8 in the IOSurface; the capture must
        // encode the red and blue channels in RGBA order.
        let rgba = [10, 20, 30, 255, 40, 50, 60, 255];
        let surface = crate::cpu::surface(size, &rgba).expect("a CPU surface");
        let captured = png_from_surface(&surface).expect("a captured PNG");
        assert_eq!((captured.width, captured.height), (2, 1));
        let (width, height, pixels) = decode_rgba(&captured.png);
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels, rgba);
    }

    #[test]
    fn capturing_a_hand_built_surface_maps_the_rgba_format_directly() {
        let size = PhysicalSize::new(1, 1);
        let layout = SurfaceLayout::new(FrameFormat::Rgba8, nsh_render_core::ColorSpace::Srgb);
        let owned = OwnedSurface::create(size, layout).expect("an RGBA surface");
        assert!(owned.lock());
        // SAFETY: the CPU lock is held and the allocation covers one texel.
        unsafe {
            std::slice::from_raw_parts_mut(owned.base_address(), 4)
                .copy_from_slice(&[7, 8, 9, 255]);
        }
        owned.unlock();
        let ptr = owned.ptr();
        // SAFETY: `owned` keeps the surface alive for this call.
        let shared = unsafe { SharedSurface::from_raw(ptr, size) };
        let captured = png_from_surface(&shared).expect("a captured PNG");
        let (_, _, pixels) = decode_rgba(&captured.png);
        assert_eq!(pixels, [7, 8, 9, 255]);
        drop(owned);
    }
}
