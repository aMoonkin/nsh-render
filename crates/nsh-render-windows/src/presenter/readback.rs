//! The cached Direct2D bitmap of one readback frame.

use nsh_platform_windows::windows::Win32::Graphics::{
    Direct2D::{
        Common::{D2D_SIZE_U, D2D1_PIXEL_FORMAT},
        D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_PROPERTIES1, ID2D1Bitmap1, ID2D1DeviceContext,
    },
    Dxgi::Common::DXGI_FORMAT_R8G8B8A8_UNORM,
};
use nsh_render_core::{AlphaMode, RenderFrame};

use super::shared::alpha_mode;

pub(crate) fn frame_bitmap(
    dc: &ID2D1DeviceContext,
    frame: &RenderFrame,
    scale: f32,
    alpha: AlphaMode,
) -> Option<ID2D1Bitmap1> {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        log::warn!(
            "nsh-render-windows: a frame of {} bytes does not fill {width}x{height} RGBA8",
            frame.pixels.len()
        );
        return None;
    }
    let properties = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_R8G8B8A8_UNORM,
            alphaMode: alpha_mode(alpha),
        },
        dpiX: 96.0 * scale,
        dpiY: 96.0 * scale,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    // SAFETY: a COM call on the live context nsh draws with.
    let bitmap = unsafe {
        dc.CreateBitmap(
            D2D_SIZE_U {
                width: frame.size.width,
                height: frame.size.height,
            },
            None,
            0,
            &properties,
        )
    };
    let bitmap = match bitmap {
        Ok(bitmap) => bitmap,
        Err(error) => {
            log::warn!("nsh-render-windows: cannot create the frame bitmap: {error}");
            return None;
        }
    };
    // SAFETY: the bitmap is `frame.size` of RGBA8 and the tightly packed
    // source holds exactly that many bytes.
    if let Err(error) =
        unsafe { bitmap.CopyFromMemory(None, frame.pixels.as_ptr().cast(), frame.size.width * 4) }
    {
        log::warn!("nsh-render-windows: cannot fill the frame bitmap: {error}");
        return None;
    }
    Some(bitmap)
}
