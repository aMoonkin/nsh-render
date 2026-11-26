//! The frames a platform presenter receives and the Windows shared-texture
//! handshake.
//!
//! A renderer never hands a platform its GPU objects directly: a frame is
//! either CPU pixels, an opaque Apple IOSurface valid for the present call,
//! or a Windows shared D3D12 texture the presenter opens through the pool's
//! NT handles.

#[cfg(any(target_vendor = "apple", target_os = "windows"))]
use std::ffi::c_void;
#[cfg(target_vendor = "apple")]
use std::ptr::NonNull;
#[cfg(target_os = "windows")]
use std::sync::Arc;

use crate::{PhysicalSize, RenderFrame};

/// The number of target slots in every presenter's pool: enough frames in
/// flight to cover a display side that holds the last one shown.
pub const TARGET_SLOTS: usize = 3;

/// A Windows display adapter's Locally Unique Identifier: the per-boot
/// identity DXGI, D3D11 and D3D12 all agree on. A presenter that shares GPU
/// objects with the host only works when both devices run on the same
/// adapter, so the host's LUID pins the renderer's adapter selection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AdapterLuid {
    /// The high 32 bits of the LUID (the Win32 `LUID::HighPart`, as bits).
    pub high: u32,
    /// The low 32 bits of the LUID (the Win32 `LUID::LowPart`).
    pub low: u32,
}

impl AdapterLuid {
    /// A LUID from its two halves; the signed Win32 `HighPart` is passed as
    /// its bit pattern (`as u32`).
    pub fn new(high: u32, low: u32) -> Self {
        Self { high, low }
    }
}

/// The NT handles of one shared pool, taken by a presenter when it opens the
/// pool.
///
/// An NT handle keeps its object alive until it is closed, so a handle the
/// presenter takes and never uses must still be closed; every take leaves a
/// null handle behind and the record closes whatever is left when it drops,
/// which makes "the presenter closes what it takes" and "a failed open
/// closes it too" the same rule.
///
/// The handles are raw `HANDLE` values because the contract has no Windows
/// API dependency; a presenter converts them to its own `HANDLE` type.
#[cfg(target_os = "windows")]
pub struct SharedHandles {
    textures: [*mut c_void; TARGET_SLOTS],
    produced: *mut c_void,
    consumed: *mut c_void,
}

#[cfg(target_os = "windows")]
impl SharedHandles {
    /// Wraps the pool's live handles, taking ownership of them.
    pub fn new(
        textures: [*mut c_void; TARGET_SLOTS],
        produced: *mut c_void,
        consumed: *mut c_void,
    ) -> Self {
        Self {
            textures,
            produced,
            consumed,
        }
    }

    /// Takes one texture's NT handle (a null one when it was taken before).
    pub fn take_texture(&mut self, index: usize) -> *mut c_void {
        match self.textures.get_mut(index) {
            Some(handle) => std::mem::replace(handle, std::ptr::null_mut()),
            None => std::ptr::null_mut(),
        }
    }

    /// Takes the `produced` fence's NT handle.
    pub fn take_produced(&mut self) -> *mut c_void {
        std::mem::replace(&mut self.produced, std::ptr::null_mut())
    }

    /// Takes the `consumed` fence's NT handle.
    pub fn take_consumed(&mut self) -> *mut c_void {
        std::mem::replace(&mut self.consumed, std::ptr::null_mut())
    }
}

#[cfg(target_os = "windows")]
impl Drop for SharedHandles {
    fn drop(&mut self) {
        // SAFETY: every handle is one this pool exported and nobody closed;
        // taken handles are null and skipped.
        unsafe {
            for handle in self.textures {
                close(handle);
            }
            close(self.produced);
            close(self.consumed);
        }
    }
}

// SAFETY: NT handles are process-wide kernel objects: moving the record that
// owns them to another thread changes nothing about who may close them, and
// the D3D12 device that created them is free-threaded.
#[cfg(target_os = "windows")]
unsafe impl Send for SharedHandles {}

#[cfg(target_os = "windows")]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// Closes one NT handle, if it is one.
///
/// SAFETY: `handle` must be a live handle this record owns and nobody has
/// closed yet.
#[cfg(target_os = "windows")]
unsafe fn close(handle: *mut c_void) {
    // The Windows `HANDLE::is_invalid` treats the pseudo-handle -1 as
    // invalid too; a shared handle is never that, but keep the same rule.
    if !handle.is_null() && handle != usize::MAX as *mut c_void {
        // SAFETY: the caller guarantees a live handle this record owns.
        let _ = unsafe { CloseHandle(handle) };
    }
}

/// The Windows shared-texture pool a presenter opens.
///
/// The renderer implements this over its GPU-side pool; the presenter sees
/// only the adapter it must sit on, the extents and the one-time handle
/// handshake and rejection handshake.
#[cfg(target_os = "windows")]
pub trait TexturePool: Send + Sync + 'static {
    /// The adapter both devices must sit on for the handles to open.
    fn adapter_luid(&self) -> AdapterLuid;
    /// The pool's physical extent.
    fn size(&self) -> PhysicalSize;
    /// The handles to open on the host's device, or `None` when they were
    /// taken already: a pool is opened once.
    fn take_handles(&self) -> Option<SharedHandles>;
    /// Reports that the host opened the pool: its frames reach the screen
    /// without a CPU copy.
    fn mark_accepted(&self);
    /// Reports that the host could not open the pool: `retry` asks for a
    /// rebuilt pool (its device was in flux); otherwise the renderer falls
    /// back to CPU readback for the rest of this generation.
    fn reject(&self, retry: bool);
}

/// A Metal-rendered IOSurface handed to a platform presenter.
///
/// The surface is opaque to the contract: the renderer passes the live
/// `IOSurfaceRef` pointer and the presenter casts it to its own object
/// type. The surface is neither retained nor released here; the producer
/// keeps it alive across the present call and the platform presenter only
/// reads it there.
#[cfg(target_vendor = "apple")]
#[derive(Clone, Copy)]
pub struct SharedSurface {
    ptr: NonNull<c_void>,
    size: PhysicalSize,
    serial: u64,
    generation: u64,
}

#[cfg(target_vendor = "apple")]
impl SharedSurface {
    /// Wraps a live IOSurface for one frame.
    ///
    /// The frame identity starts at zero; the renderer attaches it with
    /// [`Self::with_identity`].
    ///
    /// # Safety
    ///
    /// `ptr` is a live IOSurface for the duration of the present call; the
    /// surface is not retained here.
    pub unsafe fn from_raw(ptr: NonNull<c_void>, size: PhysicalSize) -> Self {
        Self {
            ptr,
            size,
            serial: 0,
            generation: 0,
        }
    }

    /// Records the frame's `(serial, generation)` identity.
    pub fn with_identity(mut self, serial: u64, generation: u64) -> Self {
        self.serial = serial;
        self.generation = generation;
        self
    }

    /// The raw `IOSurfaceRef` pointer.
    pub fn as_ptr(&self) -> NonNull<c_void> {
        self.ptr
    }

    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The frame serial.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The device generation that produced the frame.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

// SAFETY: the producer keeps the surface alive across the present call and
// the platform presenter only reads it there, on the main queue it is
// handed to.
#[cfg(target_vendor = "apple")]
unsafe impl Send for SharedSurface {}
// SAFETY: shared references permit only reading the pointer and the frame
// metadata.
#[cfg(target_vendor = "apple")]
unsafe impl Sync for SharedSurface {}

/// A shared D3D12 texture a Windows presenter opens through its NT handles.
#[cfg(target_os = "windows")]
pub struct SharedFrame {
    /// The pool the texture belongs to: the presenter opens it once and
    /// reports back through its handshake.
    pub pool: Arc<dyn TexturePool>,
    /// Which of the pool's textures holds this frame.
    pub slot: usize,
    /// The `produced` fence value a presenter waits on before drawing it.
    pub value: u64,
    /// The frame's physical size.
    pub size: PhysicalSize,
    /// The frame serial.
    pub serial: u64,
    /// The device generation that produced the frame.
    pub generation: u64,
}

/// One frame handed to a platform presenter.
#[non_exhaustive]
pub enum Frame {
    /// Pixels copied out of the GPU.
    Readback(RenderFrame),
    /// A Metal-rendered surface, valid for the duration of the call.
    #[cfg(target_vendor = "apple")]
    Surface(SharedSurface),
    /// A shared D3D12 texture the presenter opens through its NT handles.
    #[cfg(target_os = "windows")]
    Shared(SharedFrame),
}

impl Frame {
    /// The frame serial regardless of its presentation representation.
    pub fn serial(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.serial,
            #[cfg(target_vendor = "apple")]
            Self::Surface(surface) => surface.serial(),
            #[cfg(target_os = "windows")]
            Self::Shared(frame) => frame.serial,
        }
    }

    /// The device generation that produced the frame.
    pub fn generation(&self) -> u64 {
        match self {
            Self::Readback(frame) => frame.generation,
            #[cfg(target_vendor = "apple")]
            Self::Surface(surface) => surface.generation(),
            #[cfg(target_os = "windows")]
            Self::Shared(frame) => frame.generation,
        }
    }

    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        match self {
            Self::Readback(frame) => frame.size,
            #[cfg(target_vendor = "apple")]
            Self::Surface(surface) => surface.size(),
            #[cfg(target_os = "windows")]
            Self::Shared(frame) => frame.size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_vendor = "apple")]
    use std::{ffi::c_void, ptr::NonNull};

    #[test]
    fn a_readback_frame_reports_its_identity_and_extent() {
        let frame = Frame::Readback(RenderFrame {
            pixels: vec![0; 16],
            size: PhysicalSize::new(2, 2),
            serial: 7,
            generation: 3,
        });
        assert_eq!(frame.serial(), 7);
        assert_eq!(frame.generation(), 3);
        assert_eq!(frame.size(), PhysicalSize::new(2, 2));
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn a_surface_frame_keeps_the_identity_the_renderer_attached() {
        let ptr = NonNull::new(0x1000 as *mut c_void).unwrap();
        let surface =
            unsafe { SharedSurface::from_raw(ptr, PhysicalSize::new(4, 5)) }.with_identity(11, 4);
        let frame = Frame::Surface(surface);
        assert_eq!(frame.serial(), 11);
        assert_eq!(frame.generation(), 4);
        assert_eq!(frame.size(), PhysicalSize::new(4, 5));
        assert_eq!(surface.as_ptr(), ptr);
    }
}
