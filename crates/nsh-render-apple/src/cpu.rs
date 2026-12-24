//! The framework's one copy for a CPU source: pixels into an IOSurface.
//!
//! A source that renders on the CPU cannot hand over an IOSurface of its
//! own, so the framework makes one and writes the pixels into it. That
//! write is the one copy a CPU source pays; the compositor then shows the
//! surface like any zero-copy frame, and it is reported as
//! [`nsh_render_core::PresentMode::Upload`], not as a GPU readback.
//!
//! The returned [`SharedSurface`] borrows a surface this module keeps alive
//! for a few frames: the host's frame sink synchronously retains the surface
//! into the queued delivery before presentation runs asynchronously on the
//! main queue, so a small ring covers the gap until that retain plus any
//! frame the layer is still showing.

use std::cell::RefCell;
use std::collections::VecDeque;

use nsh_render_core::{ColorSpace, FrameFormat, PhysicalSize, RenderError, SharedSurface};

use crate::iosurface::{OwnedSurface, SurfaceLayout, SurfaceLockGuard};

/// How many recently written surfaces stay retained. The host retains each
/// surface synchronously in its frame sink when the frame is queued, before
/// the main-queue presentation runs; the ring covers the call and any frame
/// the layer still shows.
const KEPT_SURFACES: usize = 8;

thread_local! {
    /// The surfaces recent calls returned, kept until they age out.
    static KEPT: RefCell<VecDeque<OwnedSurface>> = const { RefCell::new(VecDeque::new()) };
}

/// Writes tightly packed RGBA8 pixels into a fresh BGRA8 IOSurface and
/// returns it as a frame.
///
/// # Errors
///
/// When `rgba` is not exactly `width * height * 4` bytes, or the surface
/// cannot be allocated or mapped.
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

    let surface = create_surface(size)?;
    {
        let mut guard = SurfaceLockGuard::write(surface.as_ref())?;
        let width = size.width as usize;
        let height = size.height as usize;
        let row_bytes = width
            .checked_mul(4)
            .ok_or_else(|| RenderError::invalid("the frame row overflows usize"))?;
        if width == 0
            || height == 0
            || guard.width() != width
            || guard.height() != height
            || guard.bytes_per_element() != 4
        {
            return Err(RenderError::invalid(format!(
                "the IOSurface layout does not match the {}x{} CPU frame",
                size.width, size.height
            )));
        }
        let stride = guard.bytes_per_row();
        if stride < row_bytes {
            return Err(RenderError::invalid(format!(
                "the IOSurface row stride {stride} is shorter than {row_bytes} bytes"
            )));
        }
        let last_end = height
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(stride))
            .and_then(|offset| offset.checked_add(row_bytes))
            .ok_or_else(|| RenderError::invalid("the frame extent overflows usize"))?;
        if guard.alloc_size() < last_end {
            return Err(RenderError::invalid(
                "the IOSurface allocation is shorter than the frame",
            ));
        }
        for row in 0..height {
            let source = &rgba[row * width * 4..row * width * 4 + width * 4];
            let destination = guard.row_mut(row);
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

    let ptr = surface.ptr();
    // Keep the surface alive past the synchronous frame-sink retain, releasing
    // the oldest once the ring is full.
    KEPT.with(|kept| {
        let mut kept = kept.borrow_mut();
        kept.push_back(surface);
        while kept.len() > KEPT_SURFACES {
            kept.pop_front();
        }
    });
    // SAFETY: the surface lives in the ring above, and the host's frame sink
    // retains it synchronously before main-queue presentation runs.
    Ok(unsafe { SharedSurface::uploaded(ptr, size) })
}

/// Creates a BGRA8, sRGB-tagged surface with IOSurface's required row
/// stride.
fn create_surface(size: PhysicalSize) -> Result<OwnedSurface, RenderError> {
    let layout = SurfaceLayout::new(FrameFormat::Bgra8, ColorSpace::Srgb);
    OwnedSurface::create(size, layout)
        .ok_or_else(|| RenderError::invalid("IOSurfaceCreate failed for a CPU frame"))
}

#[cfg(test)]
mod tests {
    use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

    use super::*;
    use crate::iosurface::SurfaceLockGuard as Guard;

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
        // SAFETY: the CPU ring keeps the surface alive for this test.
        let surface = unsafe {
            frame
                .as_ptr()
                .cast::<objc2_io_surface::IOSurfaceRef>()
                .as_ref()
        };
        let options = IOSurfaceLockOptions::ReadOnly;
        let mut seed = 0_u32;
        // SAFETY: a live surface this helper owns, locked read-only.
        let locked = unsafe { surface.lock(options, &mut seed) };
        assert_eq!(locked, 0, "IOSurface lock failed with {locked}");
        let row = surface.bytes_per_row();
        let base = surface.base_address().as_ptr().cast::<u8>();
        // SAFETY: the read-only lock is held and the first row is in bounds.
        let first = unsafe { std::slice::from_raw_parts(base, 4) };
        assert_eq!(first, [3, 2, 0, 255], "the first pixel is BGRA8");
        assert!(row >= 16, "the row stride covers four BGRA8 texels");
        // SAFETY: matching unlock of the lock taken above.
        let unlocked = unsafe { surface.unlock(options, &mut seed) };
        assert_eq!(unlocked, 0, "IOSurface unlock failed with {unlocked}");
    }

    #[test]
    fn a_padded_odd_width_frame_keeps_every_row_in_place() {
        let size = PhysicalSize::new(3, 3);
        let mut rgba = vec![0_u8; 3 * 3 * 4];
        for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[
                (index * 10 + 1) as u8,
                (index * 10 + 2) as u8,
                (index * 10 + 3) as u8,
                255,
            ]);
        }
        let frame = surface(size, &rgba).expect("an IOSurface-backed CPU frame");
        assert_eq!(frame.size(), size);
        // SAFETY: the CPU ring keeps the surface alive for this test.
        let raw = unsafe { frame.as_ptr().cast::<IOSurfaceRef>().as_ref() };
        assert!(raw.bytes_per_row() >= 12, "an odd 3-texel row is padded");
        let guard = Guard::read(raw).expect("a read lock");
        assert_eq!(guard.width(), 3);
        assert_eq!(guard.height(), 3);
        for (row, source) in rgba.as_chunks::<12>().0.iter().enumerate() {
            let stored = guard.row(row);
            for (input, output) in source
                .as_chunks::<4>()
                .0
                .iter()
                .zip(stored.as_chunks::<4>().0)
            {
                assert_eq!(output, &[input[2], input[1], input[0], input[3]]);
            }
        }
    }

    #[test]
    fn empty_frames_are_rejected() {
        for size in [
            PhysicalSize::new(0, 0),
            PhysicalSize::new(4, 0),
            PhysicalSize::new(0, 4),
        ] {
            let Err(error) = surface(size, &[]) else {
                panic!("{size:?} is not a renderable frame");
            };
            assert_eq!(
                error.code,
                nsh_render_core::protocol::codes::INVALID_OPERATION
            );
        }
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
