//! The frames a platform presenter receives, their delivery channel and the
//! Windows shared-texture handshake.
//!
//! A renderer never hands a platform its GPU objects directly: a frame is an
//! opaque Apple IOSurface valid for the present call, a Windows shared D3D12
//! texture the presenter opens through the pool's NT handles, a Linux
//! DMA-BUF, or CPU pixels on Linux's portable GTK path and the web (which
//! have no shared device transport). CPU pixels are also a frame under the
//! test-only `readback-frames` feature.
//!
//! A frame never travels alone: the [`FrameOutlet`] a host hands a source
//! wraps every [`Frame`] in a [`FrameDelivery`] carrying the [`FrameLease`]
//! that reports when the host dropped the delivery. That release is the
//! backpressure a pushing source respects: it takes a lease with
//! [`FrameOutlet::acquire`] before producing a frame and is never more than
//! the outlet's [`credits`](FrameOutlet::credits) — the depth of the pool
//! the host's backend built — frames ahead of the presenter. A source with
//! its own target pool — the contract's driven model, whose pool slots
//! already bound production — presents through [`FrameOutlet::present`],
//! and the lease still reports the host's hold.
//!
//! A frame carries no identity of its own either: the outlet stamps each
//! delivery with the view's serial and with the generation last reported
//! through [`FrameOutlet::set_generation`], so the gate's staleness rule is
//! the library's bookkeeping, never the source's.

use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

#[cfg(any(target_vendor = "apple", target_os = "windows"))]
use std::ffi::c_void;
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_vendor = "apple")]
use std::ptr::NonNull;

use crate::PhysicalSize;
#[cfg(any(
    target_os = "linux",
    target_arch = "wasm32",
    feature = "readback-frames"
))]
use crate::RenderFrame;
#[cfg(target_os = "linux")]
use crate::{AlphaMode, ColorSpace, FrameFormat, RenderError};

/// The default number of target slots in a presenter's pool: enough frames
/// in flight to cover a display side that holds the last one shown.
///
/// A backend may let the application choose a different depth (the wgpu
/// backend's `WgpuOptions::slots`); this constant is that option's default,
/// so every existing caller keeps its meaning.
pub const TARGET_SLOTS: usize = 3;

/// The fewest target slots a pool may have: one being rendered and one the
/// display side may still hold.
pub const MIN_TARGET_SLOTS: usize = 2;

/// The most target slots a pool may have. Each slot costs
/// `width × height × 4` bytes of GPU memory, and beyond this point the
/// memory is spent without buying hidden latency.
pub const MAX_TARGET_SLOTS: usize = 8;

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
    textures: Vec<*mut c_void>,
    produced: *mut c_void,
    consumed: *mut c_void,
}

#[cfg(target_os = "windows")]
impl SharedHandles {
    /// Wraps a pool of the default depth's live handles, taking ownership of
    /// them.
    pub fn new(
        textures: [*mut c_void; TARGET_SLOTS],
        produced: *mut c_void,
        consumed: *mut c_void,
    ) -> Self {
        Self::from_handles(textures.into_iter().collect(), produced, consumed)
    }

    /// Wraps a pool's live handles, taking ownership of them. One handle per
    /// texture, in slot order; the pool may have a depth other than
    /// [`TARGET_SLOTS`] (the wgpu backend's configurable frame-pool depth).
    pub fn from_handles(
        textures: Vec<*mut c_void>,
        produced: *mut c_void,
        consumed: *mut c_void,
    ) -> Self {
        Self {
            textures,
            produced,
            consumed,
        }
    }

    /// How many texture handles the pool carries: one per slot, in the depth
    /// the producer built the pool at.
    ///
    /// A presenter opens this many textures — not [`TARGET_SLOTS`] — so a
    /// pool the application deepened (the wgpu backend's configurable
    /// frame-pool depth) reaches the screen with every slot it has.
    pub fn texture_count(&self) -> usize {
        self.textures.len()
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
            for handle in self.textures.drain(..) {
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
    /// The texel format of the pool's textures. A presenter uses it to open
    /// the handles with the matching device format (SDR RGBA8 or HDR
    /// RGBA16F) and to report the right `targetBytes`.
    fn format(&self) -> crate::FrameFormat {
        crate::FrameFormat::Rgba8
    }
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
/// reads it there. Like every frame, it carries no identity: the
/// [`FrameOutlet`] stamps the delivery that wraps it.
#[cfg(target_vendor = "apple")]
#[derive(Clone, Copy)]
pub struct SharedSurface {
    ptr: NonNull<c_void>,
    size: PhysicalSize,
    uploaded: bool,
}

#[cfg(target_vendor = "apple")]
impl SharedSurface {
    /// Wraps a live IOSurface for one frame.
    ///
    /// # Safety
    ///
    /// `ptr` is a live IOSurface for the duration of the present call; the
    /// surface is not retained here.
    pub unsafe fn from_raw(ptr: NonNull<c_void>, size: PhysicalSize) -> Self {
        Self {
            ptr,
            size,
            uploaded: false,
        }
    }

    /// Wraps a surface the framework's CPU helper filled.
    ///
    /// The presenter reports such a frame as [`crate::PresentMode::Upload`]
    /// instead of as a renderer's zero-copy handoff, so a source that
    /// declares a zero-copy path cannot make an upload look like one.
    ///
    /// # Safety
    ///
    /// `ptr` is a live IOSurface holding `size`'s pixels for the duration of
    /// the present call; the surface is not retained here.
    pub unsafe fn uploaded(ptr: NonNull<c_void>, size: PhysicalSize) -> Self {
        Self {
            ptr,
            size,
            uploaded: true,
        }
    }

    /// Whether the pixels were written on the CPU by the framework.
    pub fn is_uploaded(&self) -> bool {
        self.uploaded
    }

    /// The raw `IOSurfaceRef` pointer.
    pub fn as_ptr(&self) -> NonNull<c_void> {
        self.ptr
    }

    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        self.size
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
///
/// Like every frame, it carries no identity: the [`FrameOutlet`] stamps the
/// delivery that wraps it.
#[cfg(target_os = "windows")]
pub struct SharedFrame {
    /// The pool the texture belongs to: the presenter opens it once and
    /// reports back through its handshake.
    pub pool: Arc<dyn TexturePool>,
    /// Whether the framework's CPU helper filled this texture.
    ///
    /// A presenter reports such a frame as [`crate::PresentMode::Upload`] instead
    /// of as a renderer's zero-copy handoff, so an upload cannot be
    /// mistaken for one.
    pub uploaded: bool,
    /// Which of the pool's textures holds this frame.
    pub slot: usize,
    /// The `produced` fence value a presenter waits on before drawing it.
    pub value: u64,
    /// The frame's physical size.
    pub size: PhysicalSize,
}

/// One plane of a Linux DMA-BUF frame.
///
/// The plane owns its file descriptor: dropping the plane (or the frame that
/// carries it) closes it. A presenter that hands the descriptor to another
/// component must keep its own duplicate alive for as long as that component
/// reads it.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct DmaBufPlane {
    fd: OwnedFd,
    offset: u32,
    stride: u32,
}

#[cfg(target_os = "linux")]
impl DmaBufPlane {
    /// Wraps one plane's descriptor, byte offset and row stride.
    pub fn new(fd: OwnedFd, offset: u32, stride: u32) -> Self {
        Self { fd, offset, stride }
    }

    /// The plane's DMA-BUF file descriptor.
    pub fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    /// The byte offset of the plane's first row.
    pub fn offset(&self) -> u32 {
        self.offset
    }

    /// The byte stride between consecutive rows.
    pub fn stride(&self) -> u32 {
        self.stride
    }
}

/// A Linux DMA-BUF frame: one or more DMA-BUF planes the presenter imports
/// into the display compositor without a CPU copy.
///
/// The constructor validates the extent, format, plane count and row
/// strides, so a constructed frame is always internally consistent. The
/// presenter owns the shape the display accepts; a format or modifier the
/// host cannot import is reported as a capability error.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub struct DmaBufFrame {
    size: PhysicalSize,
    format: FrameFormat,
    color_space: ColorSpace,
    alpha: AlphaMode,
    modifier: u64,
    planes: Vec<DmaBufPlane>,
    /// An optional explicit sync file descriptor that becomes readable when
    /// the frame's GPU work completes.
    sync_fd: Option<OwnedFd>,
}

#[cfg(target_os = "linux")]
impl DmaBufFrame {
    /// Builds a validated DMA-BUF frame.
    ///
    /// # Errors
    ///
    /// When the extent is empty, the format is outside RGBA8/BGRA8, the
    /// plane count is outside `1..=4`, or a plane's stride is too short for
    /// one row of the format.
    pub fn new(
        size: PhysicalSize,
        format: FrameFormat,
        color_space: ColorSpace,
        alpha: AlphaMode,
        modifier: u64,
        planes: Vec<DmaBufPlane>,
    ) -> Result<Self, RenderError> {
        let frame = Self {
            size,
            format,
            color_space,
            alpha,
            modifier,
            planes,
            sync_fd: None,
        };
        frame.validate()?;
        Ok(frame)
    }

    /// Attaches an explicit sync file descriptor signalled when the frame's
    /// GPU work completes.
    pub fn with_sync_fd(mut self, sync_fd: OwnedFd) -> Self {
        self.sync_fd = Some(sync_fd);
        self
    }

    /// The explicit sync file descriptor, if one was attached.
    pub fn sync_fd(&self) -> Option<&OwnedFd> {
        self.sync_fd.as_ref()
    }

    /// Takes the explicit sync file descriptor, leaving the frame without
    /// one.
    pub fn take_sync_fd(&mut self) -> Option<OwnedFd> {
        self.sync_fd.take()
    }

    /// Validates the frame's extent, format, plane count and row strides.
    pub fn validate(&self) -> Result<(), RenderError> {
        if self.size.is_empty() {
            return Err(RenderError::invalid(
                "a DMA-BUF frame needs a non-empty extent",
            ));
        }
        if !matches!(self.format, FrameFormat::Rgba8 | FrameFormat::Bgra8) {
            return Err(RenderError::unavailable(format!(
                "DMA-BUF frames support RGBA8/BGRA8 only; {:?} is not supported yet",
                self.format
            )));
        }
        if self.planes.is_empty() || self.planes.len() > 4 {
            return Err(RenderError::invalid(format!(
                "a DMA-BUF frame must carry between 1 and 4 planes, not {}",
                self.planes.len()
            )));
        }
        let row_bytes = self
            .size
            .width
            .checked_mul(self.format.bytes_per_texel())
            .ok_or_else(|| RenderError::invalid("the DMA-BUF row size overflows"))?;
        for (index, plane) in self.planes.iter().enumerate() {
            if plane.stride == 0 {
                return Err(RenderError::invalid(format!(
                    "DMA-BUF plane {index} has a zero row stride"
                )));
            }
            // Only the primary plane's stride must cover a full row; an
            // auxiliary plane of a multi-plane format can be narrower (subsampled)
            // unless the layout is explicitly linear.
            if (index == 0 || self.modifier == 0) && plane.stride < row_bytes {
                return Err(RenderError::invalid(format!(
                    "DMA-BUF plane {index} stride {} is shorter than {row_bytes} bytes per row",
                    plane.stride
                )));
            }
        }
        Ok(())
    }

    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        self.size
    }

    /// The frame's texel layout.
    pub fn format(&self) -> FrameFormat {
        self.format
    }

    /// The frame's color space.
    pub fn color_space(&self) -> ColorSpace {
        self.color_space
    }

    /// How the frame's alpha composites.
    pub fn alpha(&self) -> AlphaMode {
        self.alpha
    }

    /// The DRM format modifier describing the buffer's memory layout.
    pub fn modifier(&self) -> u64 {
        self.modifier
    }

    /// The frame's DMA-BUF planes.
    pub fn planes(&self) -> &[DmaBufPlane] {
        &self.planes
    }
}

/// One frame handed to a platform presenter.
///
/// A native build has one representation per platform: an Apple surface, a
/// Windows shared texture, or on Linux a DMA-BUF (zero-copy) or CPU pixels
/// through the GTK presenter's portable path. CPU pixels (`Frame::Readback`)
/// exist on the web, which has no zero-copy transport, on Linux, whose GTK
/// presenter displays them without requiring a shared graphics device, or
/// under the `readback-frames` feature, which is for tests and the software
/// backend. Native Apple and Windows builds drop it unless `readback-frames`
/// is enabled for tests; a GPU source there that cannot export reports an
/// error instead of falling back to a readback.
#[non_exhaustive]
pub enum Frame {
    /// Pixels copied out of the GPU, or produced by a CPU source.
    ///
    /// On Linux the GTK presenter shows these through a `GdkMemoryTexture`
    /// (`PresentMode::Readback`, or `Upload` for a CPU source's frame).
    /// Present on the web too, and in every build under the
    /// `readback-frames` feature.
    #[cfg(any(
        target_os = "linux",
        target_arch = "wasm32",
        feature = "readback-frames"
    ))]
    Readback(RenderFrame),
    /// A Linux DMA-BUF the GTK compositor imports without a CPU copy.
    #[cfg(target_os = "linux")]
    DmaBuf(DmaBufFrame),
    /// A Metal-rendered surface, valid for the duration of the call.
    #[cfg(target_vendor = "apple")]
    Surface(SharedSurface),
    /// A shared D3D12 texture the presenter opens through its NT handles.
    #[cfg(target_os = "windows")]
    Shared(SharedFrame),
}

impl Frame {
    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        match self {
            #[cfg(any(
                target_os = "linux",
                target_arch = "wasm32",
                feature = "readback-frames"
            ))]
            Self::Readback(frame) => frame.size,
            #[cfg(target_os = "linux")]
            Self::DmaBuf(frame) => frame.size(),
            #[cfg(target_vendor = "apple")]
            Self::Surface(surface) => surface.size(),
            #[cfg(target_os = "windows")]
            Self::Shared(frame) => frame.size,
        }
    }
}

/// A thread-safe destination for completed frames.
pub type FrameSink = Arc<dyn Fn(FrameDelivery) + Send + Sync + 'static>;

/// How many deliveries a host holds before a pushing source waits.
#[derive(Default)]
struct ReleaseLedger {
    held: AtomicUsize,
}

/// One frame's hold on the presenter: dropping it reports the release of
/// the delivery that carried it.
///
/// A lease is never handed out bare — it reaches the host inside the
/// [`FrameDelivery`] it belongs to, so the release is always "the host
/// dropped the delivery". A pushing source holds one briefly between
/// [`FrameOutlet::acquire`] and [`FrameOutlet::deliver`].
pub struct FrameLease {
    ledger: Arc<ReleaseLedger>,
}

impl Drop for FrameLease {
    fn drop(&mut self) {
        self.ledger.held.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A hook run when the host drops a delivery: the source's own release of
/// whatever it lent the frame (a target slot held until the presentation
/// side finished with it).
pub type ReleaseHook = Box<dyn FnOnce() + Send + 'static>;

/// A hook run when the host actually presented a delivery: the source's
/// confirmation that the frame reached the display (a target slot committed
/// as the one on screen). A delivery a newer frame supersedes, or one torn
/// down with its host, is dropped without running it.
pub type PresentHook = Box<dyn FnOnce() + Send + 'static>;

/// The release hook as a field, so it runs when a delivery is dropped
/// without making [`FrameDelivery`] itself carry a `Drop` impl (a host may
/// still move the frame out of a delivery it consumed).
struct ReleaseOnDrop(Option<ReleaseHook>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        // Dropping a boxed `FnOnce` does not call it: run the source's own
        // release explicitly.
        if let Some(release) = self.0.take() {
            release();
        }
    }
}

/// One frame on its way to a platform presenter.
///
/// The delivery owns the [`FrameLease`] that reports the host's release:
/// the lease is declared after the frame so it is dropped after it, and a
/// host that stores the delivery (a presenter holding the newest frame)
/// holds the lease with it. Dropping the delivery — replaced by a newer
/// one, consumed into the presenter's own resource, or torn down with the
/// host — is the release signal a pushing source waits on.
///
/// The delivery also owns the frame's identity: the [`FrameOutlet`] stamps
/// the serial and the generation as it hands the frame over, so a source
/// never numbers its own frames.
pub struct FrameDelivery {
    /// The frame itself.
    pub frame: Frame,
    /// The delivery's serial, stamped by the outlet: the order of this
    /// view's deliveries.
    serial: u64,
    /// The generation the source last reported through
    /// [`FrameOutlet::set_generation`].
    generation: u64,
    /// Held for its drop, declared after the frame so the release follows
    /// the frame's own teardown; never read.
    _lease: FrameLease,
    /// The source's own release hook, run as this delivery drops: its last
    /// word on a frame the host will never present (a superseded delivery)
    /// and its bookkeeping for one it just presented.
    _release: ReleaseOnDrop,
    /// The source's confirmation hook, run only by
    /// [`Self::confirm_presented`] when the host actually put the frame on
    /// screen. A superseded or torn-down delivery drops it unrun, so a slot
    /// that was never shown is never mistaken for the one on screen.
    presented: Option<PresentHook>,
}

impl FrameDelivery {
    fn new(
        frame: Frame,
        lease: FrameLease,
        serial: u64,
        generation: u64,
        release: Option<ReleaseHook>,
        presented: Option<PresentHook>,
    ) -> Self {
        Self {
            frame,
            serial,
            generation,
            _lease: lease,
            _release: ReleaseOnDrop(release),
            presented,
        }
    }

    /// Confirms that the host presented this frame, running the source's
    /// present hook once. A host that never calls it (a superseded delivery,
    /// a torn-down host) leaves the hook unrun and the source's committed
    /// state untouched.
    pub fn confirm_presented(&mut self) {
        if let Some(presented) = self.presented.take() {
            presented();
        }
    }

    /// The frame serial regardless of its presentation representation.
    pub fn serial(&self) -> u64 {
        self.serial
    }

    /// The device generation that produced the frame.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// The frame's physical extent.
    pub fn size(&self) -> PhysicalSize {
        self.frame.size()
    }
}

/// Where a renderer hands its frames to a host.
///
/// The outlet wraps the presenter's [`FrameSink`] with the ledger that
/// counts the deliveries the host still holds. Two delivery styles share
/// it, one per clock mode:
///
/// - A **driven** source renders into its own target pool, whose slot
///   rules already bound production to what the presenter released (the
///   model the contract names: the Windows consumed fence, the Apple
///   surface's in-use flag, the readback completion). It hands frames to
///   [`Self::present`], which attaches a lease without a credit check.
/// - A **pushing** source owns its render loop and must never produce a
///   frame the presenter has not released: it takes a lease with
///   [`Self::acquire`] *before* producing and hands both to
///   [`Self::deliver`]. When `acquire` returns `None` the presenter holds
///   all [`Self::credits`] deliveries and the source must skip, coalesce
///   or wait — it must not produce anyway.
///
/// The outlet also owns the frame identity: every delivery is stamped with
/// the view's serial — the order of this outlet's deliveries, which is the
/// ordering the gate observes — and with the generation last reported
/// through [`Self::set_generation`] (0 until then). A source never numbers
/// its own frames.
///
/// An outlet is cheap to clone. The clone shares the sink, the release
/// ledger, the serial and the generation, so a host that presents from two
/// places — its stage 1 frame path and a stage 2 target pool that submits
/// into the same view — still stamps one serial order and one ledger. Two
/// independently constructed outlets would number their deliveries apart
/// and could make the gate drop a current frame as stale.
#[derive(Clone)]
pub struct FrameOutlet {
    sink: FrameSink,
    ledger: Arc<ReleaseLedger>,
    serial: Arc<AtomicU64>,
    generation: Arc<AtomicU64>,
    credits: usize,
}

impl FrameOutlet {
    /// Wraps the host's frame sink: one outlet per attached view.
    ///
    /// The outlet offers [`TARGET_SLOTS`] credits. A host whose backend
    /// builds a pool at another depth passes it through
    /// [`Self::with_credits`] instead.
    pub fn new(sink: FrameSink) -> Self {
        Self::with_credits(sink, TARGET_SLOTS)
    }

    /// Wraps the host's frame sink with `credits` deliveries a pushing
    /// source may have in flight at once.
    ///
    /// A host passes the depth its backend built the view's target pool
    /// at, so [`Self::credits`] and the pool's depth agree. A source that
    /// [`Self::present`]s (the driven model) never draws on the credits;
    /// its pool remains its brake.
    pub fn with_credits(sink: FrameSink, credits: usize) -> Self {
        Self {
            sink,
            ledger: Arc::new(ReleaseLedger::default()),
            serial: Arc::new(AtomicU64::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
            credits,
        }
    }

    /// The generation stamped on every delivery from now on.
    ///
    /// Only a renderer that rebuilds its device calls this, at the
    /// rebuild: the serial keeps climbing while the generation moves, so
    /// the gate accepts the fresh device's frames and a late frame of the
    /// superseded generation never reaches the presenter. The default is
    /// 0: a source with no device to lose never calls it.
    pub fn set_generation(&self, generation: u64) {
        self.generation.store(generation, Ordering::Release);
    }

    /// The deliveries a pushing source may have in flight at once.
    ///
    /// The number is the depth the host's backend built the view's target
    /// pool at — for the wgpu backend, `WgpuOptions::slots`, the same value
    /// `RenderStats::pool_slots` reports — so a pushing source's
    /// backpressure matches the pool it draws into. A host that does not
    /// configure a depth (or an outlet made with [`Self::new`]) offers the
    /// contract's default [`TARGET_SLOTS`]; [`Self::with_credits`] sets
    /// another.
    pub fn credits(&self) -> usize {
        self.credits
    }

    /// The deliveries the host has not dropped yet.
    pub fn in_flight(&self) -> usize {
        self.ledger.held.load(Ordering::Acquire)
    }

    /// Takes one credit for a frame a pushing source is about to produce,
    /// or returns `None` while the presenter still holds all of them.
    pub fn acquire(&self) -> Option<FrameLease> {
        let mut held = self.ledger.held.load(Ordering::Acquire);
        loop {
            if held >= self.credits {
                return None;
            }
            match self.ledger.held.compare_exchange_weak(
                held,
                held + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(FrameLease {
                        ledger: self.ledger.clone(),
                    });
                }
                Err(actual) => held = actual,
            }
        }
    }

    /// Hands `frame` to the presenter under `lease`; the lease — and with
    /// it the credit — returns when the host drops the delivery.
    pub fn deliver(&self, lease: FrameLease, frame: Frame) {
        self.deliver_with_release(lease, frame, None, None);
    }

    /// Hands `frame` to the presenter under `lease`, running `release` when
    /// the host drops the delivery and `presented` only when the host
    /// actually shows the frame.
    ///
    /// A pushing source that owns several presentation slots uses this to
    /// keep the slot on screen protected while a newer frame is queued and
    /// to reclaim a slot exactly when its delivery drops.
    pub fn deliver_with_hooks(
        &self,
        lease: FrameLease,
        frame: Frame,
        release: impl FnOnce() + Send + 'static,
        presented: impl FnOnce() + Send + 'static,
    ) {
        self.deliver_with_release(
            lease,
            frame,
            Some(Box::new(release)),
            Some(Box::new(presented)),
        );
    }

    fn deliver_with_release(
        &self,
        lease: FrameLease,
        frame: Frame,
        release: Option<ReleaseHook>,
        presented: Option<PresentHook>,
    ) {
        (self.sink)(FrameDelivery::new(
            frame,
            lease,
            self.serial.fetch_add(1, Ordering::AcqRel) + 1,
            self.generation.load(Ordering::Acquire),
            release,
            presented,
        ));
    }

    /// Hands `frame` to the presenter with a lease that is not drawn from
    /// the credits: a source whose own target pool bounds production (the
    /// driven model) presents through here, and the lease still reports
    /// the host's hold in [`Self::in_flight`].
    pub fn present(&self, frame: Frame) {
        self.present_with_release(frame, || {});
    }

    /// Hands `frame` to the presenter like [`Self::present`], and runs
    /// `release` when the host drops the delivery.
    ///
    /// A source whose own target pool keeps a slot held past the hand-off
    /// (an Apple IOSurface the display side has not presented yet) passes
    /// the slot's hold here, so the slot is reclaimed exactly when the
    /// host is done with the frame — never before.
    pub fn present_with_release(&self, frame: Frame, release: impl FnOnce() + Send + 'static) {
        self.present_with_hooks(frame, release, || {});
    }

    /// Hands `frame` to the presenter like [`Self::present`], running
    /// `release` when the host drops the delivery and `presented` only when
    /// the host actually shows the frame.
    ///
    /// The distinction is what lets a source keep the slot on screen
    /// protected while a newer frame is still queued: a delivery a newer
    /// one supersedes never confirms, so the newer slot does not become the
    /// reused one before the layer took it.
    pub fn present_with_hooks(
        &self,
        frame: Frame,
        release: impl FnOnce() + Send + 'static,
        presented: impl FnOnce() + Send + 'static,
    ) {
        self.ledger.held.fetch_add(1, Ordering::AcqRel);
        self.deliver_with_release(
            FrameLease {
                ledger: self.ledger.clone(),
            },
            frame,
            Some(Box::new(release)),
            Some(Box::new(presented)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_vendor = "apple")]
    use std::{ffi::c_void, ptr::NonNull};

    #[cfg(any(
        target_os = "linux",
        target_arch = "wasm32",
        feature = "readback-frames"
    ))]
    #[test]
    fn a_readback_frame_reports_its_extent() {
        let frame = Frame::Readback(RenderFrame::new(vec![0; 16], PhysicalSize::new(2, 2)));
        assert_eq!(frame.size(), PhysicalSize::new(2, 2));
    }

    #[cfg(target_os = "linux")]
    fn test_fd() -> OwnedFd {
        use std::os::fd::AsFd;
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        stream.as_fd().try_clone_to_owned().unwrap()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dma_buf_frame_validates_and_reports_its_extent() {
        let size = PhysicalSize::new(4, 2);
        let frame = DmaBufFrame::new(
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Premultiplied,
            0,
            vec![DmaBufPlane::new(test_fd(), 0, 16)],
        )
        .expect("a valid DMA-BUF frame");
        assert_eq!(frame.size(), size);
        assert_eq!(frame.format(), FrameFormat::Rgba8);
        assert_eq!(frame.alpha(), AlphaMode::Premultiplied);
        assert_eq!(frame.modifier(), 0);
        assert_eq!(frame.planes().len(), 1);
        assert_eq!(frame.planes()[0].stride(), 16);
        assert_eq!(Frame::DmaBuf(frame).size(), size);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_dma_buf_frames_sync_fd_is_optional_and_can_be_taken() {
        let size = PhysicalSize::new(4, 2);
        let frame = DmaBufFrame::new(
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            vec![DmaBufPlane::new(test_fd(), 0, 16)],
        )
        .expect("a valid DMA-BUF frame");
        assert!(frame.sync_fd().is_none());
        let mut frame = frame.with_sync_fd(test_fd());
        let sync_fd = frame.sync_fd().expect("the attached sync fd");
        let raw = std::os::fd::AsRawFd::as_raw_fd(sync_fd);
        assert!(raw >= 0);
        let taken = frame.take_sync_fd().expect("the taken sync fd");
        assert_eq!(std::os::fd::AsRawFd::as_raw_fd(&taken), raw);
        assert!(frame.sync_fd().is_none());
        assert!(frame.take_sync_fd().is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_malformed_dma_buf_frame_is_rejected() {
        let plane = || DmaBufPlane::new(test_fd(), 0, 16);
        let invalid = DmaBufFrame::new(
            PhysicalSize::default(),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            vec![plane()],
        );
        assert_eq!(
            invalid.expect_err("empty extent").code,
            crate::protocol::codes::INVALID_OPERATION
        );
        let short_stride = DmaBufFrame::new(
            PhysicalSize::new(4, 2),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            vec![DmaBufPlane::new(test_fd(), 0, 8)],
        );
        assert_eq!(
            short_stride.expect_err("short stride").code,
            crate::protocol::codes::INVALID_OPERATION
        );
        let zero_stride = DmaBufFrame::new(
            PhysicalSize::new(4, 2),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            1,
            vec![
                DmaBufPlane::new(test_fd(), 0, 16),
                DmaBufPlane::new(test_fd(), 0, 0),
            ],
        );
        assert_eq!(
            zero_stride.expect_err("zero auxiliary stride").code,
            crate::protocol::codes::INVALID_OPERATION
        );
        // A tiled multi-plane format's auxiliary plane may have a shorter
        // stride than a full RGBA row.
        let auxiliary = DmaBufFrame::new(
            PhysicalSize::new(4, 2),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0x1234,
            vec![
                DmaBufPlane::new(test_fd(), 0, 16),
                DmaBufPlane::new(test_fd(), 0, 4),
            ],
        );
        assert!(auxiliary.is_ok(), "{auxiliary:?}");
        let no_planes = DmaBufFrame::new(
            PhysicalSize::new(4, 2),
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            0,
            Vec::new(),
        );
        assert_eq!(
            no_planes.expect_err("no planes").code,
            crate::protocol::codes::INVALID_OPERATION
        );
        let hdr = DmaBufFrame::new(
            PhysicalSize::new(4, 2),
            FrameFormat::Rgba16Float,
            ColorSpace::Hdr,
            AlphaMode::Opaque,
            0,
            vec![DmaBufPlane::new(test_fd(), 0, 32)],
        );
        assert_eq!(
            hdr.expect_err("HDR DMA-BUF").code,
            crate::protocol::codes::FEATURE_UNAVAILABLE
        );
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn a_surface_frame_reports_its_extent_and_raw_pointer() {
        let ptr = NonNull::new(0x1000 as *mut c_void).unwrap();
        let surface = unsafe { SharedSurface::from_raw(ptr, PhysicalSize::new(4, 5)) };
        let frame = Frame::Surface(surface);
        assert_eq!(frame.size(), PhysicalSize::new(4, 5));
        assert_eq!(surface.as_ptr(), ptr);
    }

    /// A one-pixel frame in whatever representation this build has: a
    /// readback frame where the variant exists, otherwise the platform's
    /// zero-copy frame. The outlet tests only read its extent.
    #[cfg(any(
        target_os = "linux",
        target_arch = "wasm32",
        feature = "readback-frames"
    ))]
    fn frame() -> Frame {
        Frame::Readback(RenderFrame::new(vec![0; 4], PhysicalSize::new(1, 1)))
    }

    #[cfg(all(
        target_vendor = "apple",
        not(any(
            target_os = "linux",
            target_arch = "wasm32",
            feature = "readback-frames"
        ))
    ))]
    fn frame() -> Frame {
        let ptr = NonNull::new(0x1000 as *mut c_void).unwrap();
        Frame::Surface(unsafe { SharedSurface::from_raw(ptr, PhysicalSize::new(1, 1)) })
    }

    #[cfg(all(
        target_os = "windows",
        not(any(
            target_os = "linux",
            target_arch = "wasm32",
            feature = "readback-frames"
        ))
    ))]
    fn frame() -> Frame {
        struct Pool;
        impl TexturePool for Pool {
            fn adapter_luid(&self) -> AdapterLuid {
                AdapterLuid::default()
            }
            fn size(&self) -> PhysicalSize {
                PhysicalSize::new(1, 1)
            }
            fn take_handles(&self) -> Option<SharedHandles> {
                None
            }
            fn mark_accepted(&self) {}
            fn reject(&self, _retry: bool) {}
        }
        Frame::Shared(SharedFrame {
            pool: Arc::new(Pool),
            uploaded: false,
            slot: 0,
            value: 0,
            size: PhysicalSize::new(1, 1),
        })
    }

    fn holding_sink() -> (FrameSink, Arc<std::sync::Mutex<Vec<FrameDelivery>>>) {
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: FrameSink = Arc::new({
            let held = held.clone();
            move |delivery| {
                held.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(delivery)
            }
        });
        (sink, held)
    }

    #[test]
    fn a_delivery_carries_the_identity_the_outlet_stamps() {
        let serials = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink: FrameSink = Arc::new({
            let serials = serials.clone();
            move |delivery| {
                serials.lock().unwrap_or_else(|e| e.into_inner()).push((
                    delivery.serial(),
                    delivery.generation(),
                    delivery.size(),
                ));
            }
        });
        let outlet = FrameOutlet::new(sink);
        outlet.present(frame());
        outlet.present(frame());
        // A device rebuild reports its generation at the rebuild; the
        // serial keeps climbing across it.
        outlet.set_generation(2);
        outlet.present(frame());
        assert_eq!(
            *serials.lock().unwrap_or_else(|e| e.into_inner()),
            [
                (1, 0, PhysicalSize::new(1, 1)),
                (2, 0, PhysicalSize::new(1, 1)),
                (3, 2, PhysicalSize::new(1, 1)),
            ]
        );
    }

    #[test]
    fn a_held_delivery_counts_until_the_host_drops_it() {
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        assert_eq!(outlet.in_flight(), 0);
        outlet.present(frame());
        outlet.present(frame());
        assert_eq!(outlet.in_flight(), 2);
        held.lock().unwrap_or_else(|e| e.into_inner()).pop();
        assert_eq!(outlet.in_flight(), 1);
        held.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert_eq!(outlet.in_flight(), 0);
    }

    #[test]
    fn a_pushing_source_runs_out_of_credits_until_the_presenter_releases() {
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        assert_eq!(outlet.credits(), TARGET_SLOTS);
        let mut delivered = 0;
        while let Some(lease) = outlet.acquire() {
            delivered += 1;
            outlet.deliver(lease, frame());
        }
        assert_eq!(delivered, TARGET_SLOTS);
        assert_eq!(outlet.in_flight(), TARGET_SLOTS);
        // The presenter releases one: exactly one more credit exists.
        held.lock().unwrap_or_else(|e| e.into_inner()).pop();
        let lease = outlet.acquire().expect("a released credit is available");
        assert!(outlet.acquire().is_none());
        outlet.deliver(lease, frame());
        assert_eq!(outlet.in_flight(), TARGET_SLOTS);
    }

    #[test]
    fn an_outlet_offers_the_credits_it_was_built_with() {
        let (sink, _held) = holding_sink();
        let outlet = FrameOutlet::with_credits(sink, 6);
        assert_eq!(outlet.credits(), 6);
        let mut delivered = 0;
        while let Some(lease) = outlet.acquire() {
            delivered += 1;
            outlet.deliver(lease, frame());
        }
        assert_eq!(delivered, 6);
        assert_eq!(outlet.in_flight(), 6);
    }

    #[test]
    fn present_attaches_a_lease_without_drawing_a_credit() {
        // The driven style never fails, and the ledger still reports the
        // host's hold.
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        outlet.present(frame());
        assert_eq!(outlet.in_flight(), 1);
        held.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert_eq!(outlet.in_flight(), 0);
    }

    #[test]
    fn a_deliverys_release_hook_runs_when_the_host_drops_it() {
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        let released = Arc::new(AtomicUsize::new(0));
        outlet.present_with_release(frame(), {
            let released = released.clone();
            move || {
                released.fetch_add(1, Ordering::AcqRel);
            }
        });
        assert_eq!(released.load(Ordering::Acquire), 0, "not before the drop");
        assert_eq!(outlet.in_flight(), 1);
        // A superseded delivery (the host keeps only the newest) releases
        // its slot, its credit and the release hook together.
        held.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert_eq!(released.load(Ordering::Acquire), 1);
        assert_eq!(outlet.in_flight(), 0);
    }

    #[test]
    fn a_present_hook_runs_only_when_the_host_confirms() {
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        let presented = Arc::new(AtomicUsize::new(0));
        let hook = {
            let presented = presented.clone();
            move || {
                presented.fetch_add(1, Ordering::AcqRel);
            }
        };
        outlet.present_with_hooks(frame(), || {}, hook);
        assert_eq!(
            presented.load(Ordering::Acquire),
            0,
            "a queued delivery has not been presented"
        );
        // A superseded delivery is dropped without confirming: the frame
        // never reached the layer, so the source must not commit its slot.
        held.lock().unwrap_or_else(|e| e.into_inner()).clear();
        assert_eq!(presented.load(Ordering::Acquire), 0);

        let hook = {
            let presented = presented.clone();
            move || {
                presented.fetch_add(1, Ordering::AcqRel);
            }
        };
        outlet.present_with_hooks(frame(), || {}, hook);
        let mut delivery = held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .expect("the delivery is held");
        delivery.confirm_presented();
        delivery.confirm_presented();
        assert_eq!(
            presented.load(Ordering::Acquire),
            1,
            "the confirmation runs exactly once"
        );
    }

    #[test]
    fn a_delivered_frame_runs_its_release_and_present_hooks() {
        let (sink, held) = holding_sink();
        let outlet = FrameOutlet::new(sink);
        let released = Arc::new(AtomicUsize::new(0));
        let presented = Arc::new(AtomicUsize::new(0));
        let lease = outlet.acquire().expect("a credit");
        outlet.deliver_with_hooks(
            lease,
            frame(),
            {
                let released = released.clone();
                move || {
                    released.fetch_add(1, Ordering::AcqRel);
                }
            },
            {
                let presented = presented.clone();
                move || {
                    presented.fetch_add(1, Ordering::AcqRel);
                }
            },
        );
        assert_eq!(outlet.in_flight(), 1);
        let mut delivery = held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop()
            .expect("the delivery is held");
        assert_eq!(released.load(Ordering::Acquire), 0);
        delivery.confirm_presented();
        assert_eq!(presented.load(Ordering::Acquire), 1);
        assert_eq!(released.load(Ordering::Acquire), 0);
        drop(delivery);
        assert_eq!(released.load(Ordering::Acquire), 1);
        assert_eq!(outlet.in_flight(), 0);
    }
}
