//! Shared IOSurface helpers: allocation, layout, locking and the owned and
//! retained wrappers.
//!
//! The Apple hosts create IOSurfaces on three paths — the target pool's
//! slots, the framework's CPU upload and PNG capture — so the property
//! dictionary FFI, the FourCC tags, the lock guard and the wrappers that
//! supply the generated `IOSurfaceRef` type's missing `Send`/`Sync` markers
//! live here exactly once.

use std::{ffi::c_void, ptr::NonNull};

use nsh_render_core::{ColorSpace, Frame, FrameFormat, PhysicalSize, RenderError};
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

unsafe extern "C" {
    /// `IOSurfaceGetBaseAddress`, declared directly so a null mapping can be
    /// checked instead of tripping the generated binding's non-null panic.
    #[link_name = "IOSurfaceGetBaseAddress"]
    fn iosurface_get_base_address(surface: &IOSurfaceRef) -> *mut c_void;
}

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

impl AsRef<IOSurfaceRef> for OwnedSurface {
    fn as_ref(&self) -> &IOSurfaceRef {
        &self.0
    }
}

impl OwnedSurface {
    /// Allocates one surface at `size` in `layout`, or `None` if the extent
    /// cannot be represented or IOSurface creation fails.
    pub(crate) fn create(size: PhysicalSize, layout: SurfaceLayout) -> Option<Self> {
        let width = usize::try_from(size.width).ok()?;
        let height = usize::try_from(size.height).ok()?;
        let bytes = usize::try_from(layout.bytes_per_element).ok()?;
        let row = width.checked_mul(bytes)?;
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
                IOSurfaceRef::align_property(kIOSurfaceBytesPerRow, row),
            )
        };
        let width = i64::try_from(width).ok()?;
        let height = i64::try_from(height).ok()?;
        let bytes_per_element = i32::try_from(layout.bytes_per_element).ok()?;
        let row = i64::try_from(row).ok()?;
        let numbers = [
            CFNumber::new_i64(width),
            CFNumber::new_i64(height),
            CFNumber::new_i32(bytes_per_element),
            CFNumber::new_i64(row),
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
        // SAFETY: a live IOSurface; the raw query may return null and the
        // caller checks for that.
        unsafe { iosurface_get_base_address(self.as_ref()) }.cast::<u8>()
    }

    /// The stride between row starts, in bytes.
    pub(crate) fn bytes_per_row(&self) -> u32 {
        u32::try_from(self.0.bytes_per_row()).unwrap_or(u32::MAX)
    }

    /// The allocation's size, in bytes.
    pub(crate) fn alloc_size(&self) -> usize {
        self.0.alloc_size()
    }
}

/// The error a guard returns when a surface cannot be mapped or its layout is
/// unusable.
fn invalid_layout(reason: impl std::fmt::Display) -> RenderError {
    RenderError::invalid(format!("IOSurface: {reason}"))
}

/// A held CPU mapping of one IOSurface, unlocked on drop.
///
/// The lock is checked and the mapping's geometry validated up front, so no
/// panic between acquiring the lock and dropping the guard can leak the CPU
/// lock. Row accessors only produce slices inside the validated allocation.
pub(crate) struct SurfaceLockGuard<'a> {
    /// The locked surface.
    surface: &'a IOSurfaceRef,
    /// The lock options used to acquire the mapping.
    options: IOSurfaceLockOptions,
    /// The mapped base address; validated non-null in [`Self::lock`].
    base: *mut u8,
    /// The surface width in texels.
    width: usize,
    /// The surface height in texels.
    height: usize,
    /// The bytes one texel occupies.
    bytes_per_element: usize,
    /// The bytes one row of texels occupies, without padding.
    row_bytes: usize,
    /// The stride between row starts.
    stride: usize,
    /// The allocation's size in bytes.
    alloc_size: usize,
}

impl<'a> SurfaceLockGuard<'a> {
    /// Locks `surface` read-only.
    pub(crate) fn read(surface: &'a IOSurfaceRef) -> Result<Self, RenderError> {
        Self::lock(surface, IOSurfaceLockOptions::ReadOnly)
    }

    /// Validates the layout, takes the lock and checks the mapped base.
    fn lock(surface: &'a IOSurfaceRef, options: IOSurfaceLockOptions) -> Result<Self, RenderError> {
        let width = surface.width();
        let height = surface.height();
        let bytes_per_element = surface.bytes_per_element();
        if width == 0 || height == 0 || bytes_per_element == 0 {
            return Err(invalid_layout(format!(
                "unsupported layout ({width}x{height}, {bytes_per_element} bytes per element)"
            )));
        }
        let row_bytes = width
            .checked_mul(bytes_per_element)
            .ok_or_else(|| invalid_layout("the row extent overflows usize"))?;
        let stride = surface.bytes_per_row();
        if stride < row_bytes {
            return Err(invalid_layout(format!(
                "row stride {stride} is shorter than a row of {row_bytes} bytes"
            )));
        }
        let alloc_size = surface.alloc_size();
        let last_end = height
            .checked_sub(1)
            .and_then(|rows| rows.checked_mul(stride))
            .and_then(|offset| offset.checked_add(row_bytes))
            .ok_or_else(|| invalid_layout("the frame extent overflows usize"))?;
        if alloc_size < last_end {
            return Err(invalid_layout(format!(
                "allocation of {alloc_size} bytes is shorter than the last row end {last_end}"
            )));
        }
        // SAFETY: a null seed pointer is allowed and `options` is either the
        // read-only or the ordinary read/write lock.
        let locked = unsafe { surface.lock(options, std::ptr::null_mut()) };
        if locked != 0 {
            return Err(invalid_layout(format!(
                "cannot lock the surface ({locked})"
            )));
        }
        // The guard owns the lock from here on, so every early return or
        // unwinding path unlocks it.
        let guard = Self {
            surface,
            options,
            // SAFETY: `surface` is locked and live for the borrow.
            base: unsafe { iosurface_get_base_address(surface) }.cast::<u8>(),
            width,
            height,
            bytes_per_element,
            row_bytes,
            stride,
            alloc_size,
        };
        if guard.base.is_null() {
            return Err(invalid_layout("the mapped base address is null"));
        }
        Ok(guard)
    }

    /// The surface width in texels.
    pub(crate) fn width(&self) -> usize {
        self.width
    }

    /// The surface height in texels.
    pub(crate) fn height(&self) -> usize {
        self.height
    }

    /// The bytes one texel occupies.
    pub(crate) fn bytes_per_element(&self) -> usize {
        self.bytes_per_element
    }

    /// The stride between row starts.
    pub(crate) fn bytes_per_row(&self) -> usize {
        self.stride
    }

    /// The allocation's size in bytes.
    pub(crate) fn alloc_size(&self) -> usize {
        self.alloc_size
    }

    /// One row's tightly packed pixels.
    pub(crate) fn row(&self, row: usize) -> &[u8] {
        assert!(row < self.height, "IOSurface row out of range");
        let offset = row * self.stride;
        // SAFETY: `row < height` and the validated last row end covers this
        // row's `row_bytes` bytes inside `alloc_size`.
        unsafe { std::slice::from_raw_parts(self.base.add(offset), self.row_bytes) }
    }
}

/// An exclusive CPU write mapping of an [`OwnedSurface`], unlocked on drop.
///
/// Borrowing `&mut OwnedSurface` enforces exclusive access to the pixel buffer
/// while the IOSurface write lock is held.
pub(crate) struct SurfaceWriteLock<'a> {
    guard: SurfaceLockGuard<'a>,
}

impl<'a> SurfaceWriteLock<'a> {
    /// Locks `surface` exclusively for CPU writes.
    pub(crate) fn lock(surface: &'a mut OwnedSurface) -> Result<Self, RenderError> {
        Ok(Self {
            guard: SurfaceLockGuard::lock(&surface.0, IOSurfaceLockOptions(0))?,
        })
    }

    /// The surface width in texels.
    pub(crate) fn width(&self) -> usize {
        self.guard.width()
    }

    /// The surface height in texels.
    pub(crate) fn height(&self) -> usize {
        self.guard.height()
    }

    /// The bytes one texel occupies.
    pub(crate) fn bytes_per_element(&self) -> usize {
        self.guard.bytes_per_element()
    }

    /// The stride between row starts.
    pub(crate) fn bytes_per_row(&self) -> usize {
        self.guard.bytes_per_row()
    }

    /// The allocation's size in bytes.
    pub(crate) fn alloc_size(&self) -> usize {
        self.guard.alloc_size()
    }

    /// One row's tightly packed pixels, writable.
    pub(crate) fn row_mut(&mut self, row: usize) -> &mut [u8] {
        assert!(row < self.guard.height, "IOSurface row out of range");
        let offset = row * self.guard.stride;
        // SAFETY: `row < height`, the validated last row end covers this row's
        // `row_bytes` inside `alloc_size`, and `&mut OwnedSurface` plus
        // `&mut self` guarantees exclusive access to the writable lock.
        unsafe { std::slice::from_raw_parts_mut(self.guard.base.add(offset), self.guard.row_bytes) }
    }
}

impl Drop for SurfaceLockGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: matches the successful lock taken in `Self::lock`.
        unsafe {
            self.surface.unlock(self.options, std::ptr::null_mut());
        }
    }
}

/// An IOSurface retained by a host before a delivery is queued.
///
/// The producer keeps its surface alive across `frame_sink`, but a resize
/// or a device recovery may drop the target pool while this delivery is
/// still on the main queue. Retaining the surface here — before
/// `frame_sink` returns — makes that drop harmless: the queued frame's
/// surface stays valid until the delivery is presented or discarded.
pub struct RetainedSurface {
    /// Held for its retain/release lifetime; also handed to Core Animation.
    surface: CFRetained<IOSurfaceRef>,
}

// SAFETY: an IOSurface is reference counted and `CFRetain`/`CFRelease` are
// thread-safe. The raw pointer is only handed to the layer on the main
// queue; moving the retained reference between threads changes nothing
// about the surface's lifetime.
unsafe impl Send for RetainedSurface {}
// SAFETY: the same reasoning: shared access only reads the retained pointer.
unsafe impl Sync for RetainedSurface {}

impl AsRef<IOSurfaceRef> for RetainedSurface {
    fn as_ref(&self) -> &IOSurfaceRef {
        &self.surface
    }
}

impl RetainedSurface {
    /// Retains the frame's surface, when it carries one.
    ///
    /// Retaining the surface inside `frame_sink` keeps it alive past the
    /// producer's own release, however long the delivery is queued.
    ///
    /// # Safety
    ///
    /// If `frame` is [`Frame::Surface`], its raw pointer must name a live
    /// `IOSurfaceRef` for the duration of this call.
    pub unsafe fn of(frame: &Frame) -> Option<Self> {
        let Frame::Surface(surface) = frame else {
            return None;
        };
        // SAFETY: the caller guarantees the surface pointer is a live
        // `IOSurfaceRef` for this call.
        Some(Self {
            surface: unsafe { CFRetained::retain(surface.as_ptr().cast::<IOSurfaceRef>()) },
        })
    }

    /// The raw `IOSurfaceRef` pointer, valid for as long as `self` lives.
    pub fn as_ptr(&self) -> NonNull<c_void> {
        CFRetained::as_ptr(&self.surface).cast::<c_void>()
    }
}

/// The frame format an IOSurface pixel format (a FourCC) carries, or `None`
/// for a tag the capture cannot read.
///
/// `'RGhA'` is the half-float RGBA HDR layout: recognizing it makes the
/// capture answer "unavailable" instead of reading it as 8-bit BGRA. Any
/// other tag is rejected instead of being mis-swizzled as `Bgra8`.
pub(crate) fn frame_format_for_pixel_format(pixel_format: u32) -> Option<FrameFormat> {
    if pixel_format == BGRA as u32 {
        Some(FrameFormat::Bgra8)
    } else if pixel_format == RGBA as u32 {
        Some(FrameFormat::Rgba8)
    } else if pixel_format == RGHA as u32 {
        // 'RGhA': 16-bit float RGBA, the HDR target.
        Some(FrameFormat::Rgba16Float)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pixel_formats_are_recognized_and_unknown_tags_are_none() {
        assert_eq!(
            frame_format_for_pixel_format(RGHA as u32),
            Some(FrameFormat::Rgba16Float),
            "'RGhA' is the half-float target"
        );
        assert_eq!(
            frame_format_for_pixel_format(RGBA as u32),
            Some(FrameFormat::Rgba8)
        );
        assert_eq!(
            frame_format_for_pixel_format(BGRA as u32),
            Some(FrameFormat::Bgra8)
        );
        assert_eq!(frame_format_for_pixel_format(0x1234_5678), None);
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

        let linear = SurfaceLayout::new(FrameFormat::Rgba8, ColorSpace::Linear);
        assert_eq!(linear.fourcc, RGBA);
        assert_eq!(linear.bytes_per_element, 4);
        assert_eq!(linear.color_space, "kCGColorSpaceExtendedLinearSRGB");
    }

    #[test]
    fn an_owned_surface_locks_writes_and_reports_its_extent() {
        let size = PhysicalSize::new(8, 4);
        let layout = SurfaceLayout::new(FrameFormat::Bgra8, ColorSpace::Srgb);
        let mut surface = OwnedSurface::create(size, layout).expect("an IOSurface");
        assert!(surface.bytes_per_row() as usize >= 8 * 4);
        assert!(surface.alloc_size() >= (surface.bytes_per_row() as usize) * 4);
        {
            let mut guard = SurfaceWriteLock::lock(&mut surface).expect("a write lock");
            let first_row = guard.row_mut(0);
            first_row.fill(0xAB);
            assert_eq!(first_row[0], 0xAB);
        }
        let guard = SurfaceLockGuard::read(surface.as_ref()).expect("a read lock");
        assert_eq!(guard.row(0)[0], 0xAB);
        assert!(!surface.base_address().is_null());
    }
}
