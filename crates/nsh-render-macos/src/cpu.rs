//! The framework's one copy for a CPU source: pixels into an IOSurface.
//!
//! A source that renders on the CPU cannot hand over an IOSurface of its
//! own, so the framework makes one and writes the pixels into it. That
//! write is the one copy a CPU source pays; the compositor then shows the
//! surface like any zero-copy frame, and it is reported as
//! [`nsh_render_core::PresentMode::Upload`], not as a GPU readback.
//!
//! The returned [`SharedSurface`] borrows a surface this module keeps alive
//! for a few frames: the presenter's present call is synchronous, and the
//! layer retains the surface it shows, so a small ring is enough to cover a
//! frame that is still on screen.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::NonNull;

use nsh_render_core::{PhysicalSize, RenderError, SharedSurface};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{
    IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow, kIOSurfaceColorSpace,
    kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};

/// The `BGRA` IOSurface pixel format, memory order B, G, R, A.
const IOSURFACE_BGRA: i32 = 0x4247_5241;

/// How many recently written surfaces stay retained. The presenter presents
/// synchronously and the layer retains what it shows, so a handful covers
/// every frame still reachable.
const KEPT_SURFACES: usize = 8;

thread_local! {
    /// The surfaces recent calls returned, kept until they age out.
    static KEPT: RefCell<VecDeque<CFRetained<IOSurfaceRef>>> = const { RefCell::new(VecDeque::new()) };
}

/// Writes tightly packed RGBA8 pixels into a fresh BGRA8 IOSurface and
/// returns it as a frame.
///
/// # Errors
///
/// When `rgba` is not exactly `width * height * 4` bytes, or the surface
/// cannot be allocated.
pub fn surface(size: PhysicalSize, rgba: &[u8]) -> Result<SharedSurface, RenderError> {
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

    let surface = create_surface(size.width as usize, size.height as usize)?;
    let stride = surface.bytes_per_row();
    let width = size.width as usize;
    let height = size.height as usize;
    let base = surface.base_address().as_ptr().cast::<u8>();
    // SAFETY: the surface is this call's, its allocation covers
    // `stride * height` bytes, and the source buffer has
    // `width * height * 4` bytes (checked above). Core Animation reads the
    // surface only after the presenter sets it as layer contents.
    unsafe {
        for row in 0..height {
            let source = &rgba[row * width * 4..row * width * 4 + width * 4];
            let destination = std::slice::from_raw_parts_mut(base.add(row * stride), width * 4);
            for (source, destination) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(destination.as_chunks_mut::<4>().0)
            {
                // RGBA8 in, BGRA8 out: red and blue swap.
                destination[0] = source[2];
                destination[1] = source[1];
                destination[2] = source[0];
                destination[3] = source[3];
            }
        }
    }

    let ptr = NonNull::new(surface.as_ref() as *const IOSurfaceRef as *mut c_void)
        .ok_or_else(|| RenderError::invalid("the IOSurface pointer is null"))?;
    // Keep the surface alive past the presenter's synchronous present call,
    // releasing the oldest once the ring is full.
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.push_back(surface);
        while kept.len() > KEPT_SURFACES {
            kept.pop_front();
        }
    });
    // SAFETY: the surface lives in the ring above, and the presenter's
    // present call is synchronous.
    Ok(unsafe { SharedSurface::uploaded(ptr, size) })
}

/// Creates a BGRA8, sRGB-tagged surface with IOSurface's required row
/// stride.
fn create_surface(width: usize, height: usize) -> Result<CFRetained<IOSurfaceRef>, RenderError> {
    // SAFETY: IOSurface's property keys and alignment function.
    let (keys, row) = unsafe {
        (
            [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfaceBytesPerRow,
                kIOSurfacePixelFormat,
            ],
            IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width * 4),
        )
    };
    let numbers = [
        CFNumber::new_i64(width as i64),
        CFNumber::new_i64(height as i64),
        CFNumber::new_i32(4),
        CFNumber::new_i64(row as i64),
        CFNumber::new_i32(IOSURFACE_BGRA),
    ];
    let values: Vec<&CFType> = numbers.iter().map(|number| number.as_ref()).collect();
    let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
    // SAFETY: the dictionary holds IOSurface properties with CFNumber values.
    let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
        .ok_or_else(|| RenderError::invalid("IOSurfaceCreate failed for a CPU frame"))?;
    let srgb = CFString::from_static_str("kCGColorSpaceSRGB");
    // SAFETY: the sRGB name is a valid IOSurface color-space value.
    unsafe { surface.set_value(kIOSurfaceColorSpace, srgb.as_ref()) };
    Ok(surface)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cpu_frame_is_a_bgra_surface_of_the_requested_extent() {
        let size = PhysicalSize::new(4, 3);
        let mut rgba = vec![0_u8; 4 * 3 * 4];
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[index as u8, 2, 3, 255]);
        }
        let frame = surface(size, &rgba).expect("an IOSurface-backed CPU frame");
        assert_eq!(frame.size(), size);

        // Read the surface back: the helper stores BGRA8, so red and blue
        // are swapped relative to the RGBA8 input.
        let surface = unsafe {
            frame
                .as_ptr()
                .cast::<objc2_io_surface::IOSurfaceRef>()
                .as_ref()
        };
        let options = objc2_io_surface::IOSurfaceLockOptions::ReadOnly;
        let mut seed = 0_u32;
        // SAFETY: a live surface this helper owns, locked read-only.
        let locked = unsafe { surface.lock(options, &mut seed) };
        assert_eq!(locked, 0, "IOSurface lock failed with {locked}");
        let row = surface.bytes_per_row();
        let base = surface.base_address().as_ptr().cast::<u8>();
        let first = unsafe { std::slice::from_raw_parts(base, 4) };
        assert_eq!(first, [3, 2, 0, 255], "the first pixel is BGRA8");
        assert!(row >= 16, "the row stride covers four BGRA8 texels");
        // SAFETY: matching unlock of the lock taken above.
        let unlocked = unsafe { surface.unlock(options, &mut seed) };
        assert_eq!(unlocked, 0, "IOSurface unlock failed with {unlocked}");
    }

    #[test]
    fn a_wrong_pixel_count_is_an_error() {
        let size = PhysicalSize::new(2, 2);
        let Err(error) = surface(size, &[0; 15]) else {
            panic!("15 bytes is not 2x2 RGBA8");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::INVALID_OPERATION
        );
    }
}
