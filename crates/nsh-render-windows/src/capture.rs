//! Frame capture: the one-shot D3D11 staging copy of a shared frame, and
//! the test-only readback dump.
//!
//! A composed or drawn shared frame never leaves the GPU for presentation,
//! so a capture copies the presenter's snapshot texture into a staging
//! texture once, maps it, and PNG-encodes the pixels. That is the same data
//! the window shows, and it does not need the test-only `readback-frames`
//! feature. An HDR (`Rgba16Float`) snapshot is not captured yet: the PNG
//! path here handles 8-bit RGBA.

#[cfg(feature = "readback-frames")]
use nsh_render_core::RenderFrame;
use nsh_render_core::{AlphaMode, FrameFormat, PhysicalSize, RenderError};

use nsh_platform_windows::windows::Win32::Graphics::{
    Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING, ID3D11Texture2D,
    },
    Dxgi::Common::DXGI_SAMPLE_DESC,
};
use nsh_platform_windows::windows::core::Error as WindowsError;

use crate::composed::device_loss;
use crate::presenter::shared::{HostDevices, dxgi_format};

/// One failed capture call as an error: a device-loss HRESULT keeps its
/// `DEVICE_LOST` code so the host's recovery sees it, and every other
/// failure is an invalid-capture error.
fn capture_error(context: &str, error: &WindowsError) -> RenderError {
    device_loss(error).unwrap_or_else(|| RenderError::invalid(format!("{context}: {error}")))
}

/// Copies `texture` into a staging texture and encodes its pixels as PNG.
///
/// `texture` is the presenter's own snapshot of the newest frame (the copy
/// a shared frame already made), so the worker's slot is not held and no
/// readback pool is needed. The format must be 8-bit; an HDR target reports
/// that a capture is unavailable rather than returning miscoloured bytes.
/// BGRA8 pixels are swizzled to RGBA, and premultiplied RGB is un-premultiplied
/// before encoding: PNG carries straight alpha.
pub(crate) fn capture_texture(
    host: &HostDevices,
    texture: &ID3D11Texture2D,
    size: PhysicalSize,
    format: FrameFormat,
    alpha: AlphaMode,
) -> Result<Vec<u8>, RenderError> {
    if format == FrameFormat::Rgba16Float {
        return Err(RenderError::unavailable(
            "capture of an HDR (rgba16f) target is not implemented",
        ));
    }
    let width = size.width;
    let height = size.height;
    if width == 0 || height == 0 {
        return Err(RenderError::invalid("capture of an empty viewport"));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| RenderError::invalid("capture: the viewport is too wide"))?;
    let capacity = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| RenderError::invalid("capture: the viewport is too large"))?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format(format),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: a valid descriptor and an out pointer to a local.
    unsafe { host.device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .map_err(|error| capture_error("cannot make a capture staging texture", &error))?;
    let staging = staging.ok_or_else(|| RenderError::invalid("no capture staging texture"))?;
    // SAFETY: two live textures of the same extent and format on one device;
    // the snapshot is only read here, and the copy is synchronous with the
    // map below.
    unsafe { host.imm.CopyResource(&staging, texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: a staging texture created for CPU reads, mapped once. `Map`
    // waits for the copy above to complete.
    unsafe {
        host.imm.Map(
            &staging,
            0,
            D3D11_MAP_READ,
            0,
            Some(&mut mapped as *mut D3D11_MAPPED_SUBRESOURCE),
        )
    }
    .map_err(|error| capture_error("cannot map the capture texture", &error))?;
    let row_pitch = mapped.RowPitch as usize;
    if mapped.pData.is_null() || row_pitch < row_bytes {
        // A null mapping or a row shorter than the pixels it must hold would
        // make the slice arithmetic below read out of bounds.
        // SAFETY: the mapping above succeeded, so this unmaps it once.
        unsafe { host.imm.Unmap(&staging, 0) };
        return Err(RenderError::invalid(format!(
            "capture: the mapped texture is invalid (null data: {}; row pitch {row_pitch}, \
             {row_bytes} bytes per row)",
            mapped.pData.is_null()
        )));
    }
    let mut pixels = Vec::with_capacity(capacity);
    // SAFETY: the mapping covers at least `RowPitch × height` bytes; each
    // row is copied exactly once before the texture is unmapped.
    unsafe {
        let base = mapped.pData.cast::<u8>();
        for row in 0..height as usize {
            let source = std::slice::from_raw_parts(base.add(row * row_pitch), row_bytes);
            push_rgba_row(&mut pixels, format, source);
        }
        host.imm.Unmap(&staging, 0);
    }
    if alpha == AlphaMode::Premultiplied {
        unpremultiply(&mut pixels);
    }
    encode_png(width, height, &pixels)
}

/// Appends one tightly packed row of `format` to `out` as RGBA8 bytes.
fn push_rgba_row(out: &mut Vec<u8>, format: FrameFormat, source: &[u8]) {
    if format == FrameFormat::Bgra8 {
        for pixel in source.as_chunks::<4>().0 {
            out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    } else {
        out.extend_from_slice(source);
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

/// Encodes tightly packed RGBA8 pixels as PNG.
pub(crate) fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, RenderError> {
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

/// The `NSH_RENDER_CAPTURE` dump for a CPU-readback frame (test builds).
#[cfg(feature = "readback-frames")]
pub(crate) fn capture_frame(path: &std::path::Path, frame: &RenderFrame) {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!("nsh-render-windows: cannot capture a frame with no RGBA8 pixels");
        return;
    }
    match encode_png(frame.size.width, frame.size.height, &frame.pixels) {
        Ok(encoded) => match std::fs::write(path, &encoded) {
            Ok(()) => log::info!("wrote the frame capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        Err(error) => log::warn!("{error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bgra_row_is_swizzled_to_rgba() {
        let mut out = Vec::new();
        push_rgba_row(&mut out, FrameFormat::Bgra8, &[10, 20, 30, 40, 1, 2, 3, 4]);
        assert_eq!(out, [30, 20, 10, 40, 3, 2, 1, 4]);
    }

    #[test]
    fn an_rgba_row_is_copied_unchanged() {
        let mut out = Vec::new();
        push_rgba_row(&mut out, FrameFormat::Rgba8, &[10, 20, 30, 40]);
        assert_eq!(out, [10, 20, 30, 40]);
    }

    #[test]
    fn premultiplied_pixels_are_un_premultiplied() {
        let mut pixels = vec![128, 0, 0, 128, 40, 50, 60, 0];
        unpremultiply(&mut pixels);
        assert_eq!(&pixels[0..4], [255, 0, 0, 128]);
        assert_eq!(&pixels[4..8], [0, 0, 0, 0]);
    }
}
