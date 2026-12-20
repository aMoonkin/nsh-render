//! PNG capture of a presented readback frame.

use nsh_platform_linux::gtk4::{gdk, prelude::*};
use nsh_render_core::{AlphaMode, Frame, RenderError};

/// One captured frame: its extent and PNG bytes.
pub(crate) struct CapturedPng {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) png: Vec<u8>,
}

/// Encodes the pixels of one presented frame as PNG.
///
/// Premultiplied RGB is un-premultiplied first (PNG carries straight
/// alpha). An opaque frame forces every alpha byte to 255, matching what
/// the opaque presenter shows.
pub(crate) fn capture_frame(frame: &Frame, alpha: AlphaMode) -> Result<CapturedPng, RenderError> {
    let Frame::Readback(frame) = frame else {
        return Err(RenderError::unavailable(
            "capture: this frame has no pixels to capture",
        ));
    };
    let width = frame.size.width;
    let height = frame.size.height;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("capture: the frame extent overflows"))?;
    if width == 0 || height == 0 || frame.pixels.len() != expected {
        return Err(RenderError::invalid(format!(
            "capture: expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            frame.pixels.len()
        )));
    }
    let mut pixels = frame.pixels.clone();
    match alpha {
        AlphaMode::Premultiplied => unpremultiply(&mut pixels),
        AlphaMode::Opaque => {
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        _ => {}
    }
    let png = encode_png(width, height, &pixels)?;
    Ok(CapturedPng { width, height, png })
}

/// Downloads a presented GDK texture (a DMA-BUF frame included) and encodes
/// it as PNG.
///
/// `GdkTextureDownloader` is asked for straight `R8g8b8a8` (or `R8g8b8x8`
/// for opaque frames), so GDK performs the colour/alpha conversion from the
/// texture's native layout instead of `GdkTexture::download`'s premultiplied
/// Cairo ARGB32.
pub(crate) fn capture_texture(
    texture: &gdk::Texture,
    alpha: AlphaMode,
) -> Result<CapturedPng, RenderError> {
    let width = u32::try_from(texture.width()).unwrap_or(0);
    let height = u32::try_from(texture.height()).unwrap_or(0);
    if width == 0 || height == 0 {
        return Err(RenderError::invalid("capture: the texture has no pixels"));
    }
    let tight = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RenderError::invalid("capture: the texture is too wide"))?;
    let len = tight
        .checked_mul(height as usize)
        .ok_or_else(|| RenderError::invalid("capture: the texture is too large"))?;
    let mut downloader = gdk::TextureDownloader::new(texture);
    downloader.set_format(match alpha {
        AlphaMode::Opaque => gdk::MemoryFormat::R8g8b8x8,
        _ => gdk::MemoryFormat::R8g8b8a8,
    });
    let (downloaded, stride) = downloader.download_bytes();
    let downloaded: &[u8] = downloaded.as_ref();
    let last_row_end = (height as usize - 1)
        .checked_mul(stride)
        .and_then(|offset| offset.checked_add(tight))
        .ok_or_else(|| RenderError::invalid("capture: the download stride overflows"))?;
    if stride < tight || downloaded.len() < last_row_end {
        return Err(RenderError::invalid(
            "capture: GDK downloaded an under-sized texture",
        ));
    }
    let mut rgba = Vec::with_capacity(len);
    for row in 0..height as usize {
        let start = row * stride;
        rgba.extend_from_slice(&downloaded[start..start + tight]);
    }
    if alpha == AlphaMode::Opaque {
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    let png = encode_png(width, height, &rgba)?;
    Ok(CapturedPng { width, height, png })
}

/// Encodes tightly packed RGBA8 pixels as PNG.
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("capture: the frame extent overflows"))?;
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

#[cfg(test)]
mod tests {
    use nsh_platform_linux::gtk4::{gdk, glib};
    use nsh_render_core::RenderFrame;

    use super::*;

    #[test]
    fn a_presented_texture_downloads_to_rgba_png() {
        crate::test_support::run(|| {
            let pixels = [10, 20, 30, 255, 40, 50, 60, 255];
            let bytes = glib::Bytes::from(&pixels[..]);
            let texture: gdk::Texture =
                gdk::MemoryTexture::new(2, 1, gdk::MemoryFormat::R8g8b8a8, &bytes, 8).upcast();
            let captured =
                capture_texture(&texture, AlphaMode::Opaque).expect("a captured texture");
            assert_eq!((captured.width, captured.height), (2, 1));
            let decoder = png::Decoder::new(std::io::Cursor::new(&captured.png));
            let mut reader = decoder.read_info().expect("a readable PNG");
            let mut decoded = vec![0; reader.output_buffer_size().expect("a known size")];
            let info = reader.next_frame(&mut decoded).expect("one frame");
            assert_eq!(&decoded[..info.buffer_size()], &pixels[..]);
        });
    }

    #[test]
    fn a_premultiplied_texture_downloads_as_straight_rgba() {
        crate::test_support::run(|| {
            let pixels = [128_u8, 0, 0, 128];
            let bytes = glib::Bytes::from(&pixels[..]);
            let texture: gdk::Texture =
                gdk::MemoryTexture::new(1, 1, gdk::MemoryFormat::R8g8b8a8Premultiplied, &bytes, 4)
                    .upcast();
            let captured =
                capture_texture(&texture, AlphaMode::Premultiplied).expect("a captured texture");
            let decoder = png::Decoder::new(std::io::Cursor::new(&captured.png));
            let mut reader = decoder.read_info().expect("a readable PNG");
            let mut decoded = vec![0; reader.output_buffer_size().expect("a known size")];
            let info = reader.next_frame(&mut decoded).expect("one frame");
            let pixel = &decoded[..info.buffer_size()];
            assert_eq!(pixel[3], 128);
            assert!(
                pixel[0].abs_diff(255) <= 2,
                "premultiplied red un-premultiplies to 255, got {pixel:?}"
            );
        });
    }

    #[test]
    fn premultiplied_pixels_are_un_premultiplied() {
        let mut pixels = vec![128, 0, 0, 128, 40, 50, 60, 0];
        unpremultiply(&mut pixels);
        assert_eq!(&pixels[0..4], [255, 0, 0, 128]);
        assert_eq!(&pixels[4..8], [0, 0, 0, 0]);
    }

    #[test]
    fn a_png_round_trips_the_frame_pixels() {
        let frame = Frame::Readback(RenderFrame::new(
            vec![10, 20, 30, 255, 40, 50, 60, 255],
            nsh_render_core::PhysicalSize::new(2, 1),
        ));
        let captured = capture_frame(&frame, AlphaMode::Opaque).expect("a captured frame");
        assert_eq!((captured.width, captured.height), (2, 1));
        let decoder = png::Decoder::new(std::io::Cursor::new(&captured.png));
        let mut reader = decoder.read_info().expect("a readable PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("a known size")];
        let info = reader.next_frame(&mut pixels).expect("one frame");
        assert_eq!(&pixels[..info.buffer_size()], frame_pixels(&frame));
    }

    fn frame_pixels(frame: &Frame) -> &[u8] {
        let Frame::Readback(frame) = frame else {
            unreachable!()
        };
        &frame.pixels
    }

    #[test]
    fn a_wrong_pixel_count_is_an_error() {
        let frame = Frame::Readback(RenderFrame::new(
            vec![0; 15],
            nsh_render_core::PhysicalSize::new(2, 2),
        ));
        let Err(error) = capture_frame(&frame, AlphaMode::Opaque) else {
            panic!("15 bytes is not 2x2 RGBA8");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
    }
}
