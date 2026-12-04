//! Writing rasterised pixels into a host-owned target's mapped CPU storage.
//!
//! Stage 2 inverts presentation: the host owns the slots and a source writes
//! straight into the memory the host hands out. A CPU source therefore pays
//! no upload and no intermediate readback — the rasterised rows land in the
//! [`TargetHandle::CpuPixels`] mapping the lease exposes.

use nsh_render_core::{
    AcquiredTarget, FrameFormat, PhysicalSize, RenderError, TargetHandle, protocol::codes,
};

/// Writes tightly packed RGBA8 `pixels` into a host target's mapped CPU
/// storage.
///
/// `format` is the host's granted [`FrameFormat`]: `Rgba8` copies each row
/// verbatim, `Bgra8` swaps red and blue in place (the layout macOS Core
/// Animation's IOSurface grants). Every row starts at the handle's
/// `padded_bytes_per_row`, which may exceed the tightly packed width.
///
/// A handle that is not CPU pixels, an HDR format the 8-bit rasteriser
/// cannot fill, a source frame of any extent other than the granted one, or
/// storage too small for the granted extent is reported as an error. The
/// caller then returns the slot unused and falls back to stage 1 rather than
/// panicking or copying sheared rows out of a stale buffer.
pub(crate) fn write_pixels_into_target(
    target: &mut AcquiredTarget,
    pixels: &[u8],
    format: FrameFormat,
) -> Result<(), RenderError> {
    let size = target.size();
    let (bytes, padded_bytes_per_row) = match target.handle() {
        TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } => (bytes, padded_bytes_per_row),
        // A GPU-backed host target has no mapped CPU pixels to write.
        _ => {
            return Err(RenderError::new(
                codes::FEATURE_UNAVAILABLE,
                "the host target offers no CPU pixel storage",
            ));
        }
    };
    write_rows(bytes, padded_bytes_per_row, size, pixels, format)
}

/// Copies the source rows into `bytes` at the target's stride, applying the
/// destination format's channel order.
pub(crate) fn write_rows(
    bytes: &mut [u8],
    padded_bytes_per_row: u32,
    size: PhysicalSize,
    pixels: &[u8],
    format: FrameFormat,
) -> Result<(), RenderError> {
    if format == FrameFormat::Rgba16Float {
        return Err(RenderError::new(
            codes::FEATURE_UNAVAILABLE,
            "the software rasteriser produces RGBA8, not half-float texels",
        ));
    }
    let width = size.width as usize;
    let height = size.height as usize;
    let tight = width.checked_mul(4).ok_or_else(|| {
        RenderError::new(codes::INVALID_OPERATION, "the target width overflows usize")
    })?;
    let stride = padded_bytes_per_row as usize;
    if stride < tight {
        return Err(RenderError::new(
            codes::INVALID_OPERATION,
            format!("the target stride {stride} is narrower than a {tight}-byte row"),
        ));
    }
    let source_len = tight.checked_mul(height).ok_or_else(|| {
        RenderError::new(codes::INVALID_OPERATION, "the source frame overflows usize")
    })?;
    // The source must describe exactly this extent. A larger buffer is a
    // stale frame from a shrink resize: copying its rows would shear the
    // image (each row at the old, larger stride), so an over-sized source is
    // rejected alongside an under-sized one.
    if pixels.len() != source_len {
        return Err(RenderError::new(
            codes::INVALID_OPERATION,
            format!(
                "the source frame holds {} bytes, exactly {source_len} required",
                pixels.len()
            ),
        ));
    }
    // The last row needs only `tight` bytes, not a full stride: an allocation
    // that pads every row including the last still satisfies this.
    let required = if height == 0 {
        0
    } else {
        stride
            .checked_mul(height - 1)
            .and_then(|head| head.checked_add(tight))
            .ok_or_else(|| {
                RenderError::new(
                    codes::INVALID_OPERATION,
                    "the target extent overflows usize",
                )
            })?
    };
    if bytes.len() < required {
        return Err(RenderError::new(
            codes::INVALID_OPERATION,
            format!(
                "the target mapping holds {} bytes, {required} required",
                bytes.len()
            ),
        ));
    }
    for row in 0..height {
        let source = &pixels[row * tight..row * tight + tight];
        let destination = &mut bytes[row * stride..row * stride + tight];
        destination.copy_from_slice(source);
        if format == FrameFormat::Bgra8 {
            for pixel in destination.as_chunks_mut::<4>().0 {
                pixel.swap(0, 2);
            }
        }
    }
    Ok(())
}
