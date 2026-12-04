//! Shared IOSurface helpers: allocation, layout and the owned wrapper.
//!
//! The macOS host creates IOSurfaces on three paths — the target pool's
//! slots, the framework's CPU upload and PNG capture — so the property
//! dictionary FFI, the FourCC tags and the wrapper that supplies the
//! generated `IOSurfaceRef` type's missing `Send`/`Sync` markers live here
//! exactly once.

use std::{ffi::c_void, ptr::NonNull};

use nsh_render_core::{ColorSpace, FrameFormat, PhysicalSize};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceColorSpace, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};

/// The `BGRA` IOSurface pixel format, memory order B, G, R, A.
pub(crate) const BGRA: i32 = 0x4247_5241;
/// The `RGBA` IOSurface pixel format, memory order R, G, B, A.
pub(crate) const RGBA: i32 = 0x5247_4241;
/// `kCVPixelFormatType_64RGBAHalf`: half-float RGBA for the HDR path.
pub(crate) const RGHA: i32 = 0x5247_6841;

/// The IOSurface and Core Animation layout of one granted target format.
#[derive(Clone, Copy)]
pub(crate) struct SurfaceLayout {
    /// The four-character IOSurface pixel format.
    pub(crate) fourcc: i32,
    /// The bytes one texel occupies.
    pub(crate) bytes_per_element: u32,
    /// The Core Graphics color space the surface is tagged with.
    pub(crate) color_space: &'static str,
}

impl SurfaceLayout {
    /// The layout `format` and `color_space` describe.
    pub(crate) fn new(format: FrameFormat, color_space: ColorSpace) -> Self {
        // The four-character tag must match the texel order the source
        // writes: the CPU lease maps the surface directly and a mismatch
        // would swap red and blue on screen.
        let (fourcc, bytes_per_element) = match format {
            FrameFormat::Bgra8 => (BGRA, 4),
            FrameFormat::Rgba16Float => (RGHA, 8),
            // `Rgba8` and any future one-byte-per-channel, red-first
            // format.
            _ => (RGBA, 4),
        };
        // HDR and linear values pass through to the display unmapped;
        // SDR texels are sRGB.
        let color_space = match color_space {
            ColorSpace::Hdr | ColorSpace::Linear => "kCGColorSpaceExtendedLinearSRGB",
            _ => "kCGColorSpaceSRGB",
        };
        Self {
            fourcc,
            bytes_per_element,
            color_space,
        }
    }
}

/// An owned IOSurface.
///
/// `CFRetained` is safe to share across threads for an IOSurface, but the
/// generated `IOSurfaceRef` type carries no `Send`/`Sync` marker; the
/// wrapper supplies them so a surface can live in an `Arc` reachable from
/// a source's thread, the mailbox and the main queue.
pub(crate) struct OwnedSurface(CFRetained<IOSurfaceRef>);

// SAFETY: an IOSurface is reference counted and `CFRetain`/`CFRelease` are
// thread-safe. The pool checks surfaces out through atomics, so no two
// threads write the same surface without the owning code's borrowing rule.
unsafe impl Send for OwnedSurface {}
// SAFETY: the same reasoning: shared access only reads the retained pointer
// or uses IOSurface's thread-safe queries and lock.
unsafe impl Sync for OwnedSurface {}

impl OwnedSurface {
    /// Allocates one surface at `size` in `layout`, or `None` if IOSurface
    /// creation fails.
    pub(crate) fn create(size: PhysicalSize, layout: SurfaceLayout) -> Option<Self> {
        let width = size.width as usize;
        let height = size.height as usize;
        let bytes = layout.bytes_per_element as usize;
        // SAFETY: these are IOSurface's property keys and alignment
        // function.
        let (keys, row): ([&CFString; 5], usize) = unsafe {
            (
                [
                    kIOSurfaceWidth,
                    kIOSurfaceHeight,
                    kIOSurfaceBytesPerElement,
                    kIOSurfaceBytesPerRow,
                    kIOSurfacePixelFormat,
                ],
                IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, width * bytes),
            )
        };
        let numbers = [
            CFNumber::new_i64(width as i64),
            CFNumber::new_i64(height as i64),
            CFNumber::new_i32(layout.bytes_per_element as i32),
            CFNumber::new_i64(row as i64),
            CFNumber::new_i32(layout.fourcc),
        ];
        let values: Vec<&CFType> = numbers.iter().map(|number| number.as_ref()).collect();
        let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
        // SAFETY: the dictionary holds IOSurface properties with CFNumber
        // values.
        let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }?;
        // The window server converts these pixels to the display on the
        // GPU; the tag says how.
        let space = CFString::from_static_str(layout.color_space);
        // SAFETY: the color-space name is a valid IOSurface value.
        unsafe { surface.set_value(kIOSurfaceColorSpace, space.as_ref()) };
        Some(Self(surface))
    }

    /// The raw `IOSurfaceRef` pointer a source imports.
    pub(crate) fn ptr(&self) -> NonNull<c_void> {
        NonNull::new(self.0.as_ref() as *const IOSurfaceRef as *mut c_void)
            .expect("a retained IOSurface is never null")
    }

    /// Whether the window server is still reading the surface.
    pub(crate) fn is_in_use(&self) -> bool {
        self.0.is_in_use()
    }

    /// Takes the CPU mapping lock, returning whether it succeeded.
    pub(crate) fn lock(&self) -> bool {
        // SAFETY: a null seed pointer is allowed; options 0 take the ordinary
        // read/write lock.
        (unsafe { self.0.lock(IOSurfaceLockOptions(0), std::ptr::null_mut()) }) == 0
    }

    /// Releases the CPU mapping lock.
    pub(crate) fn unlock(&self) {
        // SAFETY: matches the lock taken by `lock`.
        unsafe { self.0.unlock(IOSurfaceLockOptions(0), std::ptr::null_mut()) };
    }

    /// The base address of the mapped pixels.
    pub(crate) fn base_address(&self) -> *mut u8 {
        self.0.base_address().as_ptr().cast::<u8>()
    }

    /// The stride between row starts, in bytes.
    pub(crate) fn bytes_per_row(&self) -> u32 {
        self.0.bytes_per_row() as u32
    }

    /// The allocation's size, in bytes.
    pub(crate) fn alloc_size(&self) -> usize {
        self.0.alloc_size()
    }
}

/// The frame format an IOSurface pixel format (a FourCC) carries.
///
/// `'RGhA'` is the half-float RGBA HDR layout: recognizing it makes the
/// capture answer "unavailable" instead of reading it as 8-bit BGRA.
pub(crate) fn frame_format_for_pixel_format(pixel_format: u32) -> FrameFormat {
    if pixel_format == RGBA as u32 {
        // 'RGBA'
        FrameFormat::Rgba8
    } else if pixel_format == RGHA as u32 {
        // 'RGhA': 16-bit float RGBA, the HDR target.
        FrameFormat::Rgba16Float
    } else {
        // 'BGRA', and the fallback for any tag the capture cannot read as
        // eight-bit BGRA.
        FrameFormat::Bgra8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hdr_pixel_format_is_recognized() {
        assert_eq!(
            frame_format_for_pixel_format(RGHA as u32),
            FrameFormat::Rgba16Float,
            "'RGhA' is the half-float target"
        );
        assert_eq!(
            frame_format_for_pixel_format(RGBA as u32),
            FrameFormat::Rgba8
        );
        assert_eq!(
            frame_format_for_pixel_format(BGRA as u32),
            FrameFormat::Bgra8
        );
    }

    #[test]
    fn the_layout_tags_the_native_formats() {
        let bgra = SurfaceLayout::new(FrameFormat::Bgra8, ColorSpace::Srgb);
        assert_eq!(bgra.fourcc, BGRA);
        assert_eq!(bgra.bytes_per_element, 4);
        assert_eq!(bgra.color_space, "kCGColorSpaceSRGB");

        let hdr = SurfaceLayout::new(FrameFormat::Rgba16Float, ColorSpace::Hdr);
        assert_eq!(hdr.fourcc, RGHA);
        assert_eq!(hdr.bytes_per_element, 8);
        assert_eq!(hdr.color_space, "kCGColorSpaceExtendedLinearSRGB");
    }
}
