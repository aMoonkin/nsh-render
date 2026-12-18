//! The framework's portable frame for a CPU source: validated RGBA8 pixels
//! as a readback frame the GTK presenter shows through a `GdkMemoryTexture`.
//!
//! That single copy into the texture is reported as
//! [`nsh_render_core::PresentMode::Upload`], not as a GPU readback.

use nsh_render_core::{Frame, PhysicalSize, RenderError, RenderFrame};

/// Wraps tightly packed RGBA8 pixels as a frame the Linux presenter shows.
///
/// # Errors
///
/// When `rgba` is not exactly `width * height * 4` bytes.
pub fn frame(size: PhysicalSize, rgba: &[u8]) -> Result<Frame, RenderError> {
    Ok(Frame::Readback(readback(size, rgba)?))
}

/// Wraps tightly packed RGBA8 pixels as an uploaded [`RenderFrame`].
///
/// # Errors
///
/// When `rgba` is not exactly `width * height * 4` bytes.
pub fn readback(size: PhysicalSize, rgba: &[u8]) -> Result<RenderFrame, RenderError> {
    let expected = (size.width as usize)
        .checked_mul(size.height as usize)
        .and_then(|texels| texels.checked_mul(4))
        .ok_or_else(|| RenderError::invalid("the frame extent overflows usize"))?;
    if size.is_empty() || rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {}x{}, got {}",
            size.width,
            size.height,
            rgba.len()
        )));
    }
    Ok(RenderFrame::uploaded(rgba.to_vec(), size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpu_frame_reports_as_uploaded() {
        let size = PhysicalSize::new(2, 2);
        let frame = frame(size, &[0xAB; 16]).expect("a CPU frame");
        assert_eq!(frame.size(), size);
        let Frame::Readback(readback) = &frame else {
            panic!("a Linux CPU frame is a readback frame");
        };
        assert!(readback.is_uploaded());
        assert_eq!(readback.pixels, vec![0xAB; 16]);
    }

    #[test]
    fn a_wrong_pixel_count_is_an_error() {
        let size = PhysicalSize::new(2, 2);
        let Err(error) = frame(size, &[0; 15]) else {
            panic!("15 bytes is not 2x2 RGBA8");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
    }
}
