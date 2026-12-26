//! PNG capture shared by the Apple presenters: the exact pixels of a
//! zero-copy IOSurface frame and the PNG encoder every capture path uses.
//!
//! A zero-copy frame's IOSurface is mapped and encoded directly while the
//! present call keeps it alive, so the captured pixels are exactly the frame
//! that was shown and no CPU copy of a normal frame is ever made. Each host
//! adds its own view-tree capture on top (AppKit's
//! `bitmapImageRepForCachingDisplayInRect:` or UIKit's `CGBitmapContext` +
//! `renderInContext:`).

use nsh_render_core::{AlphaMode, Frame, FrameFormat, RenderError, SharedSurface};
use objc2_io_surface::IOSurfaceRef;

use crate::iosurface::{RetainedSurface, SurfaceLockGuard, frame_format_for_pixel_format};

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
///
/// Premultiplied RGB is un-premultiplied first (PNG carries straight alpha).
/// An opaque frame forces every alpha byte to 255, matching what the opaque
/// presenter shows.
///
/// # Safety
///
/// When `frame` is a [`Frame::Surface`], its `SharedSurface` must point to a
/// live `IOSurfaceRef` for the duration of this call. Hosts satisfy this by
/// keeping the delivery (or a [`RetainedSurface`]) alive across the call.
pub unsafe fn capture_frame(frame: &Frame, alpha: AlphaMode) -> Result<CapturedPng, RenderError> {
    match frame {
        Frame::Surface(surface) => {
            // SAFETY: the caller guarantees the surface is live for this call.
            unsafe { png_from_surface(surface, alpha) }
        }
        #[cfg(feature = "readback-frames")]
        Frame::Readback(readback) => capture_readback(readback, alpha),
        _ => Err(RenderError::unavailable(
            "capture: this frame has no pixels to capture",
        )),
    }
}

/// Encodes the IOSurface behind one zero-copy frame as PNG.
///
/// The surface is locked read-only for the copy and unlocked before the
/// present call returns; the caller keeps it alive for the whole call.
///
/// # Safety
///
/// `surface` must point to a live `IOSurfaceRef` for the duration of this
/// call. The surface's pixels are read under its CPU lock, and the lock is
/// released by an RAII guard on every path.
pub unsafe fn png_from_surface(
    surface: &SharedSurface,
    alpha: AlphaMode,
) -> Result<CapturedPng, RenderError> {
    // SAFETY: the caller keeps the referenced IOSurface alive for this call;
    // this is the single dereference of the raw pointer.
    let raw = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
    capture_iosurface(raw, alpha)
}

/// Encodes a retained IOSurface as PNG.
///
/// This is the safe capture entry point: `surface` owns a reference-counted
/// `IOSurfaceRef` for the whole call, so no raw-pointer lifetime contract is
/// needed. The alpha handling matches [`capture_frame`].
pub fn png_from_retained(
    surface: &RetainedSurface,
    alpha: AlphaMode,
) -> Result<CapturedPng, RenderError> {
    capture_iosurface(surface.as_ref(), alpha)
}

/// Copies and encodes a live IOSurface's pixels.
fn capture_iosurface(surface: &IOSurfaceRef, alpha: AlphaMode) -> Result<CapturedPng, RenderError> {
    let pixel_format = surface.pixel_format();
    let format = frame_format_for_pixel_format(pixel_format).ok_or_else(|| {
        RenderError::unavailable(format!(
            "capture: unsupported IOSurface pixel format 0x{pixel_format:08X}"
        ))
    })?;
    if format == FrameFormat::Rgba16Float {
        return Err(RenderError::unavailable(
            "capture of an HDR (rgba16f) surface is not implemented",
        ));
    }
    let width = surface.width();
    let height = surface.height();
    let width_u32 = u32::try_from(width)
        .map_err(|_| RenderError::invalid("capture: the surface is too wide"))?;
    let height_u32 = u32::try_from(height)
        .map_err(|_| RenderError::invalid("capture: the surface is too tall"))?;
    let bytes_per_element = surface.bytes_per_element();
    if width == 0 || height == 0 || bytes_per_element != 4 {
        return Err(RenderError::invalid(format!(
            "capture: unsupported IOSurface layout ({width}x{height}, \
             {bytes_per_element} bytes per element)"
        )));
    }
    let row_bytes = width
        .checked_mul(4)
        .ok_or_else(|| RenderError::invalid("capture: the surface row overflows"))?;
    let stride = surface.bytes_per_row();
    if stride < row_bytes {
        return Err(RenderError::invalid(format!(
            "capture: IOSurface row stride {stride} is shorter than {row_bytes} bytes"
        )));
    }
    let last_end = height
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|offset| offset.checked_add(row_bytes))
        .ok_or_else(|| RenderError::invalid("capture: the surface extent overflows"))?;
    if surface.alloc_size() < last_end {
        return Err(RenderError::invalid(
            "capture: the IOSurface allocation is shorter than its rows",
        ));
    }
    let len = row_bytes
        .checked_mul(height)
        .ok_or_else(|| RenderError::invalid("capture: the capture extent overflows"))?;
    // Allocate before locking so an allocation failure cannot leak the lock.
    let mut rgba = Vec::with_capacity(len);
    {
        let guard = SurfaceLockGuard::read(surface)?;
        if guard.width() != width
            || guard.height() != height
            || guard.bytes_per_element() != 4
            || guard.bytes_per_row() < row_bytes
        {
            return Err(RenderError::invalid(
                "capture: the locked IOSurface layout changed",
            ));
        }
        for row in 0..height {
            let source = guard.row(row);
            if format == FrameFormat::Bgra8 {
                for pixel in source.as_chunks::<4>().0 {
                    rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
                }
            } else {
                rgba.extend_from_slice(source);
            }
        }
    }
    apply_alpha_mode(&mut rgba, alpha);
    let png = encode_png(width_u32, height_u32, &rgba)?;
    Ok(CapturedPng {
        width: width_u32,
        height: height_u32,
        png,
    })
}

/// Normalizes RGBA8 pixels for PNG: PNG carries straight alpha, and an opaque
/// target ignores alpha entirely.
pub fn apply_alpha_mode(pixels: &mut [u8], alpha: AlphaMode) {
    match alpha {
        AlphaMode::Premultiplied => unpremultiply(pixels),
        AlphaMode::Opaque => {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        _ => {}
    }
}

/// Converts premultiplied RGBA8 pixels to straight alpha in place.
fn unpremultiply(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        if alpha == 0 {
            pixel[..3].fill(0);
            continue;
        }
        for channel in &mut pixel[..3] {
            *channel = ((u32::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
        }
    }
}

/// Copies and alpha-normalizes a CPU-readback frame under the test-only
/// `readback-frames` feature.
#[cfg(feature = "readback-frames")]
fn capture_readback(
    readback: &nsh_render_core::RenderFrame,
    alpha: AlphaMode,
) -> Result<CapturedPng, RenderError> {
    let width = readback.size.width;
    let height = readback.size.height;
    if width == 0 || height == 0 {
        return Err(RenderError::invalid(
            "capture: cannot encode an empty frame",
        ));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("capture: the frame extent overflows"))?;
    if readback.pixels.len() != expected {
        return Err(RenderError::invalid(format!(
            "capture: expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            readback.pixels.len()
        )));
    }
    let mut pixels = readback.pixels.clone();
    apply_alpha_mode(&mut pixels, alpha);
    let png = encode_png(width, height, &pixels)?;
    Ok(CapturedPng { width, height, png })
}

/// Encodes tightly packed RGBA8 pixels as PNG.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    if width == 0 || height == 0 {
        return Err(RenderError::invalid(format!(
            "capture: cannot encode an empty {width}x{height} PNG"
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("capture: the PNG extent overflows"))?;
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
    use nsh_render_core::{PhysicalSize, SharedSurface};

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

    fn capture_owned(surface: &OwnedSurface, alpha: AlphaMode) -> Result<CapturedPng, RenderError> {
        let size = PhysicalSize::new(
            surface.as_ref().width() as u32,
            surface.as_ref().height() as u32,
        );
        let ptr = surface.ptr();
        // SAFETY: `surface` owns the IOSurface for this call.
        let shared = unsafe { SharedSurface::from_raw(ptr, size) };
        // SAFETY: `surface` owns the IOSurface for this call.
        unsafe { png_from_surface(&shared, alpha) }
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
    fn png_encoding_rejects_empty_and_overflowing_extents() {
        let Err(empty) = encode_png(0, 0, &[]) else {
            panic!("a zero-sized PNG is not encodable");
        };
        assert_eq!(
            empty.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
        let Err(overflow) = encode_png(u32::MAX, u32::MAX, &[]) else {
            panic!("a u32::MAX x u32::MAX PNG overflows");
        };
        assert_eq!(
            overflow.code,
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
        // SAFETY: the CPU ring keeps the surface live for this call.
        let captured = unsafe { capture_frame(&Frame::Surface(surface), AlphaMode::Opaque) }
            .expect("a captured PNG");
        assert_eq!((captured.width, captured.height), (2, 1));
        let (width, height, pixels) = decode_rgba(&captured.png);
        assert_eq!((width, height), (2, 1));
        assert_eq!(pixels, rgba);
    }

    #[test]
    fn capturing_a_hand_built_surface_maps_the_rgba_format_directly() {
        let size = PhysicalSize::new(1, 1);
        let layout = SurfaceLayout::new(FrameFormat::Rgba8, nsh_render_core::ColorSpace::Srgb);
        let mut owned = OwnedSurface::create(size, layout).expect("an RGBA surface");
        {
            let mut guard =
                crate::iosurface::SurfaceWriteLock::lock(&mut owned).expect("a write lock");
            guard.row_mut(0).copy_from_slice(&[7, 8, 9, 255]);
        }
        let captured = capture_owned(&owned, AlphaMode::Opaque).expect("a captured PNG");
        let (_, _, pixels) = decode_rgba(&captured.png);
        assert_eq!(pixels, [7, 8, 9, 255]);
    }

    #[test]
    fn capturing_a_premultiplied_surface_un_premultiplies_and_opaque_forces_alpha() {
        let size = PhysicalSize::new(1, 1);
        let layout = SurfaceLayout::new(FrameFormat::Bgra8, nsh_render_core::ColorSpace::Srgb);
        let mut owned = OwnedSurface::create(size, layout).expect("a BGRA surface");
        {
            let mut guard =
                crate::iosurface::SurfaceWriteLock::lock(&mut owned).expect("a write lock");
            // Premultiplied BGRA: blue=0, green=0, red=128, alpha=128.
            guard.row_mut(0).copy_from_slice(&[0, 0, 128, 128]);
        }
        let captured = capture_owned(&owned, AlphaMode::Premultiplied).expect("a captured PNG");
        let (_, _, pixels) = decode_rgba(&captured.png);
        assert_eq!(pixels[3], 128);
        assert!(
            pixels[0].abs_diff(255) <= 2,
            "red un-premultiplies to 255: {pixels:?}"
        );
        assert_eq!(pixels[1], 0);
        assert_eq!(pixels[2], 0);

        let opaque = capture_owned(&owned, AlphaMode::Opaque).expect("a captured PNG");
        let (_, _, pixels) = decode_rgba(&opaque.png);
        assert_eq!(pixels[3], 255);
    }

    #[test]
    fn capturing_a_padded_odd_width_surface_reads_every_row_at_its_stride() {
        let size = PhysicalSize::new(3, 3);
        let layout = SurfaceLayout::new(FrameFormat::Bgra8, nsh_render_core::ColorSpace::Srgb);
        let mut owned = OwnedSurface::create(size, layout).expect("a BGRA surface");
        let stride = owned.as_ref().bytes_per_row();
        assert!(stride >= 12, "an odd 3-texel row is padded");
        let mut expected = Vec::new();
        {
            let mut guard =
                crate::iosurface::SurfaceWriteLock::lock(&mut owned).expect("a write lock");
            for row in 0..3_u8 {
                for column in 0..3_u8 {
                    let index = row * 3 + column;
                    let rgba = [index * 10 + 1, index * 10 + 2, index * 10 + 3, 255];
                    expected.extend_from_slice(&rgba);
                    let offset = (column as usize) * 4;
                    let bgra = [rgba[2], rgba[1], rgba[0], rgba[3]];
                    guard.row_mut(row as usize)[offset..offset + 4].copy_from_slice(&bgra);
                }
            }
        }
        let captured = capture_owned(&owned, AlphaMode::Opaque).expect("a captured PNG");
        assert_eq!((captured.width, captured.height), (3, 3));
        let (width, height, pixels) = decode_rgba(&captured.png);
        assert_eq!((width, height), (3, 3));
        assert_eq!(pixels, expected);
    }

    #[test]
    fn capturing_an_hdr_surface_is_unavailable() {
        let size = PhysicalSize::new(2, 2);
        let layout = SurfaceLayout::new(FrameFormat::Rgba16Float, nsh_render_core::ColorSpace::Hdr);
        let owned = OwnedSurface::create(size, layout).expect("an HDR surface");
        let Err(error) = capture_owned(&owned, AlphaMode::Opaque) else {
            panic!("an RGBA16F surface has no PNG capture");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::FEATURE_UNAVAILABLE
        );
    }

    #[test]
    fn capturing_an_unknown_fourcc_is_rejected() {
        let size = PhysicalSize::new(1, 1);
        let layout = SurfaceLayout {
            fourcc: 0x1234_5678,
            bytes_per_element: 4,
            color_space: "kCGColorSpaceSRGB",
        };
        let owned = OwnedSurface::create(size, layout).expect("a surface");
        let Err(error) = capture_owned(&owned, AlphaMode::Opaque) else {
            panic!("an unknown FourCC is not captured as BGRA");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::FEATURE_UNAVAILABLE
        );
    }

    #[test]
    fn capturing_a_retained_surface_uses_the_safe_entry_point() {
        let size = PhysicalSize::new(2, 1);
        let rgba = [10, 20, 30, 255, 40, 50, 60, 255];
        let frame = Frame::Surface(crate::cpu::surface(size, &rgba).expect("a CPU surface"));
        // SAFETY: `cpu::surface` keeps the surface alive in its thread-local
        // ring until evicted by subsequent allocations.
        let retained = unsafe { RetainedSurface::of(&frame) }.expect("a retained surface");
        assert_eq!(
            retained.as_ptr(),
            frame_surface_ptr(&frame),
            "the retained handle names the same surface"
        );
        let captured = png_from_retained(&retained, AlphaMode::Opaque).expect("a captured PNG");
        let (_, _, pixels) = decode_rgba(&captured.png);
        assert_eq!(pixels, rgba);
    }

    fn frame_surface_ptr(frame: &Frame) -> std::ptr::NonNull<std::ffi::c_void> {
        let Frame::Surface(surface) = frame else {
            unreachable!()
        };
        surface.as_ptr()
    }
}
