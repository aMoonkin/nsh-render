//! PNG encoding of a presented frame.
//!
//! The component wraps the bytes in a `Blob` and shows it through an object
//! URL: no base64 and no string copy across the wasm→JS boundary. The rules
//! here are pure byte manipulation, so they are unit-tested on the host.

use nsh_render_core::{AlphaMode, RenderError};

/// Encodes tightly packed, straight-alpha RGBA8 pixels as PNG bytes.
pub fn png_bytes(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let expected = expected_len(width, height)?;
    if rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    encode(width, height, rgba)
}

/// Encodes RGBA8 pixels as PNG bytes, applying the granted alpha mode first.
///
/// - [`AlphaMode::Premultiplied`] converts premultiplied RGB to straight
///   alpha: PNG carries straight alpha, and a transparent viewport shown
///   over an HTML background would otherwise darken it.
/// - [`AlphaMode::Opaque`] forces every alpha byte to `255`, matching the
///   opaque viewports macOS and Windows present (`setOpaque(true)`,
///   `D2D1_ALPHA_MODE_IGNORE`): a source that leaves junk in the alpha
///   channel still shows an opaque frame.
pub fn png_bytes_with_alpha(
    width: u32,
    height: u32,
    rgba: &[u8],
    alpha: AlphaMode,
) -> Result<Vec<u8>, RenderError> {
    let expected = expected_len(width, height)?;
    if rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    match alpha {
        AlphaMode::Premultiplied => {
            let mut pixels = rgba.to_vec();
            unpremultiply(&mut pixels);
            encode(width, height, &pixels)
        }
        AlphaMode::Opaque => {
            let mut pixels = rgba.to_vec();
            for pixel in pixels.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
            encode(width, height, &pixels)
        }
        // A future mode with no web rule encodes as it arrived.
        _ => encode(width, height, rgba),
    }
}

/// The RGBA8 byte count of a `width × height` frame, or an error when the
/// extent cannot be a frame. Checked arithmetic: a corrupt size reports an
/// error instead of wrapping into a tiny buffer.
fn expected_len(width: u32, height: u32) -> Result<usize, RenderError> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            RenderError::invalid(format!(
                "capture: a {width}x{height} RGBA8 frame overflows the address space"
            ))
        })
}

fn encode(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
    }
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
    use super::*;

    /// The pixels a PNG round-trips to.
    fn decode(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(png));
        let mut reader = decoder.read_info().expect("a readable PNG");
        let mut pixels = vec![0; reader.output_buffer_size().expect("a known size")];
        let info = reader.next_frame(&mut pixels).expect("one frame");
        pixels.truncate(info.buffer_size());
        (info.width, info.height, pixels)
    }

    #[test]
    fn an_opaque_frame_forces_every_alpha_byte() {
        let png = png_bytes_with_alpha(1, 1, &[10, 20, 30, 0], AlphaMode::Opaque)
            .expect("a one-pixel frame encodes");
        let (width, height, pixels) = decode(&png);
        assert_eq!((width, height), (1, 1));
        assert_eq!(pixels, [10, 20, 30, 255]);
    }

    #[test]
    fn a_premultiplied_frame_is_converted_to_straight_alpha() {
        let png = png_bytes_with_alpha(1, 1, &[128, 0, 0, 128], AlphaMode::Premultiplied)
            .expect("a one-pixel frame encodes");
        let (_, _, pixels) = decode(&png);
        assert_eq!(pixels[3], 128, "alpha is unchanged");
        assert_eq!(pixels[0], 255, "the red channel is un-premultiplied");
        assert_eq!(&pixels[1..3], [0, 0]);

        // A fully transparent pixel carries no colour.
        let png = png_bytes_with_alpha(1, 1, &[40, 50, 60, 0], AlphaMode::Premultiplied)
            .expect("a transparent pixel encodes");
        let (_, _, pixels) = decode(&png);
        assert_eq!(pixels, [0, 0, 0, 0]);
    }

    #[test]
    fn png_bytes_encodes_straight_alpha_unchanged() {
        let png = png_bytes(1, 1, &[1, 2, 3, 4]).expect("a one-pixel frame encodes");
        let (_, _, pixels) = decode(&png);
        assert_eq!(pixels, [1, 2, 3, 4]);
    }

    #[test]
    fn a_wrong_length_is_rejected() {
        assert!(png_bytes(1, 1, &[0; 3]).is_err());
        assert!(png_bytes_with_alpha(1, 1, &[0; 3], AlphaMode::Opaque).is_err());
    }

    #[test]
    fn an_overflowing_extent_is_an_error_not_a_wrap() {
        // The checked product exceeds `usize` (and even the u32 extent), so
        // the call reports an error instead of panicking or wrapping.
        assert!(png_bytes(u32::MAX, u32::MAX, &[]).is_err());
        assert!(png_bytes_with_alpha(u32::MAX, u32::MAX, &[], AlphaMode::Opaque).is_err());
    }
}
