//! Host-owned render targets: the stage 2 hand-off contract.
//!
//! In the stage 1 model a source owns its presentation memory: it produces a
//! [`crate::Frame`] and hands it to the host through a
//! [`crate::FrameOutlet`]. Stage 2 inverts that flow — the host owns a pool
//! of targets, a source acquires one, renders into it and submits it back.
//!
//! A presenter exposes its pool as a [`Targets`]. [`Targets::description`]
//! states the shape the host can show (extent, texel format, color space,
//! alpha and sample count); [`Targets::acquire`] hands out an
//! [`AcquiredTarget`] while a slot is free and returns `None` when every
//! slot is still on screen. The acquired value carries the pool generation,
//! the slot index and the extent, and exposes the platform object behind
//! [`AcquiredTarget::handle`]. Submitting it reports a [`TargetCompletion`]:
//! the generation that drew the frame and the signal the presenter waits on
//! before showing it.
//!
//! The flow is additive. A source that keeps its own pool still uses the
//! [`crate::FrameOutlet`]; a source attached with
//! [`crate::ViewBinding::targets`] set renders into the host's slots instead.
//!
//! # Ownership rules
//!
//! An [`AcquiredTarget`] owns one lease. [`AcquiredTarget::submit`] consumes
//! the lease and reports the frame; dropping the target without submitting
//! returns the slot unused, so a source that abandons a frame never leaks a
//! slot. The presenter must not composite a target after its lease is
//! submitted, and a target must not outlive its pool — the two rules the
//! stage 1 pools already enforce.

use std::fmt;
#[cfg(target_os = "linux")]
use std::os::fd::{BorrowedFd, OwnedFd};
#[cfg(target_vendor = "apple")]
use std::ptr::NonNull;

use crate::{AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError};

/// The host-owned target pool a presenter exposes to a source.
///
/// A presenter implements this over its slots. The description is stable for
/// a pool generation but may change when the pool is rebuilt: a source must
/// re-read [`Targets::description`] after a generation bump instead of
/// caching the shape forever.
pub trait Targets: Send + Sync + 'static {
    /// The target's shape: extent, texel format, color space, alpha, samples
    /// and the pool's depth.
    fn description(&self) -> TargetDescription;

    /// A target the source can render into now, or `None` while every slot
    /// is still held by the presentation side.
    fn acquire(&self) -> Option<AcquiredTarget>;

    /// The adapter both the host and the source must run on for a shared
    /// Windows target to cross. A host that offers no Windows shared targets
    /// leaves the default, `None`.
    #[cfg(target_os = "windows")]
    fn adapter_luid(&self) -> Option<crate::AdapterLuid> {
        None
    }
}

/// The shape of the targets a [`Targets`] hands out.
///
/// The host grants what it can actually show: a source treats this as the
/// authority for the target it acquires, not as a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TargetDescription {
    /// The pool generation this description belongs to. A rebuild — a
    /// device loss, a size change — bumps it, and every target acquired
    /// afterwards carries the new value.
    pub pool_generation: u64,
    /// The physical extent the source must render.
    pub size: PhysicalSize,
    /// The texel format of the target's storage.
    pub format: FrameFormat,
    /// The color space the target's texels are authored in.
    pub color_space: ColorSpace,
    /// How the target's alpha composes with what is behind the viewport.
    pub alpha: AlphaMode,
    /// The number of samples per texel (`1`: no multisampling).
    pub sample_count: u32,
    /// The pool's depth: how many targets it can hand out at once.
    pub slot_count: usize,
}

impl TargetDescription {
    /// Describes a pool's targets exactly as the host grants them.
    pub fn new(
        pool_generation: u64,
        size: PhysicalSize,
        format: FrameFormat,
        color_space: ColorSpace,
        alpha: AlphaMode,
        sample_count: u32,
        slot_count: usize,
    ) -> Self {
        Self {
            pool_generation,
            size,
            format,
            color_space,
            alpha,
            sample_count,
            slot_count,
        }
    }

    /// The bytes one target of this shape occupies, including every sample.
    ///
    /// The count is the storage a pool pays per slot, useful to a host
    /// budgeting GPU memory; it saturates rather than overflowing for an
    /// implausibly large extent.
    pub fn bytes_per_target(&self) -> u64 {
        u64::from(self.size.width)
            .saturating_mul(u64::from(self.size.height))
            .saturating_mul(u64::from(self.format.bytes_per_texel()))
            .saturating_mul(u64::from(self.sample_count))
    }
}

/// The target shape a source wants, as a request to the host.
///
/// A host that owns a pool is not obliged to honour a hint — it grants what
/// it can show through [`TargetDescription`] — but a presenter that builds
/// its pool from [`crate::Renderer::target_hint`] uses it as the starting
/// point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TargetHint {
    /// The texel format the source would like to render in.
    pub format: FrameFormat,
    /// The color space the source would like to author in.
    pub color_space: ColorSpace,
    /// How the source wants its alpha to compose.
    pub alpha: AlphaMode,
    /// How many targets the source would like the pool to hold.
    pub slot_count: usize,
}

impl TargetHint {
    /// A hint with the given shape.
    pub fn new(
        format: FrameFormat,
        color_space: ColorSpace,
        alpha: AlphaMode,
        slot_count: usize,
    ) -> Self {
        Self {
            format,
            color_space,
            alpha,
            slot_count,
        }
    }

    /// Deviates from the hint's texel format.
    pub fn with_format(mut self, format: FrameFormat) -> Self {
        self.format = format;
        self
    }

    /// Deviates from the hint's color space.
    pub fn with_color_space(mut self, color_space: ColorSpace) -> Self {
        self.color_space = color_space;
        self
    }

    /// Deviates from the hint's alpha mode.
    pub fn with_alpha(mut self, alpha: AlphaMode) -> Self {
        self.alpha = alpha;
        self
    }

    /// Deviates from the hint's pool depth.
    pub fn with_slot_count(mut self, slot_count: usize) -> Self {
        self.slot_count = slot_count;
        self
    }
}

/// One DMA-BUF plane of a host-owned Linux target.
///
/// The descriptor is borrowed from the host's slot: a source must duplicate
/// it before handing it to an API that takes ownership, and must not retain
/// it beyond the acquired target's lifetime.
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy)]
pub struct TargetDmaBufPlane<'a> {
    /// The plane's DMA-BUF file descriptor.
    pub fd: BorrowedFd<'a>,
    /// The byte offset of the plane's first row.
    pub offset: u32,
    /// The byte stride between consecutive rows.
    pub stride: u32,
}

/// The platform object a source imports as its render target.
///
/// The contract names the handle opaquely: a source casts it to the object
/// type its own graphics API expects. The borrow is valid for one render
/// pass at most; a source must not retain the pixels or pointers beyond it.
#[non_exhaustive]
pub enum TargetHandle<'a> {
    /// A Linux DMA-BUF the source imports into a Vulkan image.
    ///
    /// Up to four plane descriptors are stored in `planes`; the first
    /// `plane_count` entries are the live planes.
    #[cfg(target_os = "linux")]
    DmaBuf {
        /// Up to four plane descriptors (first `plane_count` entries are `Some`).
        planes: [Option<TargetDmaBufPlane<'a>>; 4],
        /// How many leading entries of `planes` are live.
        plane_count: usize,
        /// The DRM format modifier describing the buffer's memory layout.
        modifier: u64,
    },
    /// An Apple IOSurface the source imports into a Metal texture.
    #[cfg(target_vendor = "apple")]
    IoSurface(NonNull<std::ffi::c_void>),
    /// A Windows shared D3D12 texture the source adopts.
    ///
    /// The texture is already in the state the source renders into. After
    /// rendering, the source signals `produced_fence` at `next_fence_value`
    /// and reports it through [`TargetCompletion::fence`]; the presenter
    /// waits on the value and signals `consumed_fence` when it is done.
    #[cfg(target_os = "windows")]
    SharedD3d12 {
        /// The shared texture's NT handle.
        texture_handle: *mut std::ffi::c_void,
        /// The fence the source signals when the frame is ready.
        produced_fence: *mut std::ffi::c_void,
        /// The fence the presenter signals when it is done with the target.
        consumed_fence: *mut std::ffi::c_void,
        /// The value to signal on `produced_fence` for this frame.
        next_fence_value: u64,
    },
    /// A browser `<canvas>` surface owned by the web host, identified by its
    /// host-assigned surface id.
    ///
    /// The source resolves the element through its own web host (the
    /// `nsh-render-web` runtime looks it up with `canvas_for_surface`) and
    /// presents into it directly: a WebGPU surface for a GPU source, or
    /// `putImageData` for a CPU source. The handle carries no browser type,
    /// so this crate stays free of `web-sys` and `wasm-bindgen`, exactly as
    /// the Apple and Windows handles stay free of their platform crates.
    #[cfg(target_arch = "wasm32")]
    WebCanvas {
        /// Opaque identifier resolved through `nsh-render-web::canvas_for_surface`.
        surface_id: u64,
    },
    /// Mapped CPU pixels the source writes directly.
    ///
    /// The buffer is `padded_bytes_per_row` per row rather than tightly
    /// packed, which is what a mapped GPU buffer or a platform surface
    /// expects; a source writes its rows at that stride.
    CpuPixels {
        /// The writable pixel storage.
        bytes: &'a mut [u8],
        /// The stride between row starts, in bytes.
        padded_bytes_per_row: u32,
    },
}

impl fmt::Debug for TargetHandle<'_> {
    /// Prints the handle's shape, never the pixel bytes.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(target_os = "linux")]
            Self::DmaBuf {
                plane_count,
                modifier,
                ..
            } => f
                .debug_struct("DmaBuf")
                .field("plane_count", plane_count)
                .field("modifier", modifier)
                .finish_non_exhaustive(),
            #[cfg(target_vendor = "apple")]
            Self::IoSurface(surface) => f.debug_tuple("IoSurface").field(surface).finish(),
            #[cfg(target_os = "windows")]
            Self::SharedD3d12 {
                texture_handle,
                produced_fence,
                consumed_fence,
                next_fence_value,
            } => f
                .debug_struct("SharedD3d12")
                .field("texture_handle", texture_handle)
                .field("produced_fence", produced_fence)
                .field("consumed_fence", consumed_fence)
                .field("next_fence_value", next_fence_value)
                .finish(),
            #[cfg(target_arch = "wasm32")]
            Self::WebCanvas { surface_id } => f
                .debug_struct("WebCanvas")
                .field("surface_id", surface_id)
                .finish(),
            Self::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } => f
                .debug_struct("CpuPixels")
                .field("len", &bytes.len())
                .field("padded_bytes_per_row", padded_bytes_per_row)
                .finish(),
        }
    }
}

/// The signal a presenter waits on before showing a submitted target.
#[derive(Debug)]
#[non_exhaustive]
pub enum TargetSync {
    /// The source finished rendering before [`AcquiredTarget::submit`]
    /// returned: the target is ready to composite.
    Ready,
    /// A Windows fence value the presenter waits on before compositing.
    #[cfg(target_os = "windows")]
    FenceValue(u64),
    /// A Linux sync file descriptor signalled when the frame's GPU work
    /// completes.
    #[cfg(target_os = "linux")]
    SyncFd(OwnedFd),
}

/// What a source reports when it submits a target.
#[derive(Debug)]
#[non_exhaustive]
pub struct TargetCompletion {
    /// The source's device generation that drew the frame. A presenter drops
    /// a target whose generation it has superseded.
    pub source_generation: u64,
    /// The signal the presenter waits on before showing the target.
    pub sync: TargetSync,
}

impl TargetCompletion {
    /// Reports a target the source finished drawing synchronously.
    pub fn ready(source_generation: u64) -> Self {
        Self {
            source_generation,
            sync: TargetSync::Ready,
        }
    }

    /// Reports a target whose GPU work the presenter must wait on: the
    /// source signalled `produced_fence` at `value`.
    #[cfg(target_os = "windows")]
    pub fn fence(source_generation: u64, value: u64) -> Self {
        Self {
            source_generation,
            sync: TargetSync::FenceValue(value),
        }
    }

    /// Reports a target whose GPU work the presenter must wait on through an
    /// explicit Linux sync file descriptor.
    #[cfg(target_os = "linux")]
    pub fn sync_fd(source_generation: u64, sync_fd: OwnedFd) -> Self {
        Self {
            source_generation,
            sync: TargetSync::SyncFd(sync_fd),
        }
    }
}

/// One acquired target's lifecycle, implemented by the host's pool.
///
/// A source never implements this: the pool hands a lease out inside an
/// [`AcquiredTarget`], and the two consuming methods are called exactly once
/// — through [`AcquiredTarget::submit`] or, when the target is dropped
/// unused, through `release`.
pub trait TargetLease: Send + 'static {
    /// The platform object to render into.
    fn handle(&mut self) -> TargetHandle<'_>;

    /// Returns the target to the presentation side and reports its
    /// completion.
    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError>;

    /// Returns the target unused: the source abandoned the frame before
    /// submitting it.
    fn release(self: Box<Self>);
}

/// One target acquired from a [`Targets`] pool.
///
/// The value owns a lease on a slot; [`Self::submit`] hands the slot back
/// with a completion, and dropping it without submitting releases the slot
/// unused.
pub struct AcquiredTarget {
    pool_generation: u64,
    slot_index: usize,
    size: PhysicalSize,
    lease: Option<Box<dyn TargetLease>>,
}

impl AcquiredTarget {
    /// Wraps one slot's lease; called by a host's [`Targets`] implementation.
    pub fn new(
        pool_generation: u64,
        slot_index: usize,
        size: PhysicalSize,
        lease: Box<dyn TargetLease>,
    ) -> Self {
        Self {
            pool_generation,
            slot_index,
            size,
            lease: Some(lease),
        }
    }

    /// The pool generation the target belongs to.
    pub fn pool_generation(&self) -> u64 {
        self.pool_generation
    }

    /// Which of the pool's slots holds this target.
    pub fn slot_index(&self) -> usize {
        self.slot_index
    }

    /// The physical extent the source must render.
    pub fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The platform object to render into.
    pub fn handle(&mut self) -> TargetHandle<'_> {
        match self.lease.as_mut() {
            Some(lease) => lease.handle(),
            // The lease is only ever taken by `submit`, which consumes the
            // target; a live target always holds one.
            None => unreachable!("an acquired target holds its lease until submit"),
        }
    }

    /// Submits the target back to the presenter with `completion`.
    ///
    /// Consumes the target: the lease is handed to the presenter, so
    /// dropping afterwards does not release the slot a second time. An error
    /// from the lease means the target was consumed but rejected; the slot
    /// belongs to the presenter either way.
    pub fn submit(mut self, completion: TargetCompletion) -> Result<(), RenderError> {
        match self.lease.take() {
            Some(lease) => lease.submit(completion),
            None => unreachable!("an acquired target holds its lease until submit"),
        }
    }
}

impl Drop for AcquiredTarget {
    /// Returns an unsubmitted target to the pool unused.
    fn drop(&mut self) {
        if let Some(lease) = self.lease.take() {
            lease.release();
        }
    }
}

impl fmt::Debug for AcquiredTarget {
    /// Prints the target's identity, never its lease or pixels.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcquiredTarget")
            .field("pool_generation", &self.pool_generation)
            .field("slot_index", &self.slot_index)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests;
