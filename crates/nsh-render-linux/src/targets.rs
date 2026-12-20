//! The Linux host-owned target pool: CPU pixel slots and DMA-BUF slots for
//! stage 2 sources.
//!
//! The portable GTK presenter has no shared graphics device to hand a GPU
//! source, so its first stage 2 backing is a generation of host-owned RGBA8
//! `CpuPixels` slots for CPU sources. A GPU source renders into host-owned
//! DMA-BUF slots instead: each slot is allocated with GBM (dynamically loaded
//! from `libgbm.so.1`, so no build-time link is required) when a DRM render
//! node is available, or with `/dev/udmabuf` as a headless fallback. A
//! source acquires a slot, writes or renders into the granted handle and
//! submits it with [`TargetSync::Ready`] or a Linux
//! [`TargetSync::SyncFd`]; the pool duplicates the slot's plane descriptors
//! into a validated [`DmaBufFrame`] and routes it through the host's
//! [`FrameOutlet`], so the coalescing mailbox, GTK presenter, capture and
//! `dmaBuf` statistics need no second path. The slot stays leased until the
//! delivery carrying the frame is released by the presenter.

use std::ffi::{CStr, CString, c_void};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, DmaBufFrame, DmaBufPlane, Frame, FrameFormat,
    FrameOutlet, MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, PhysicalSize, RenderError, RenderFrame,
    TARGET_SLOTS, TargetCompletion, TargetDescription, TargetDmaBufPlane, TargetHandle, TargetHint,
    TargetLease, TargetSync, Targets, protocol::codes,
};

/// The DRM format modifier for row-major (linear) memory.
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// GBM usage flags: renderable and linear.
const GBM_BO_USE_RENDERING: u32 = 1 << 2;
const GBM_BO_USE_LINEAR: u32 = 1 << 4;
/// `UDMABUF_CREATE` from linux/udmabuf.h.
const UDMABUF_CREATE: libc::Ioctl = 0x4018_7542 as libc::Ioctl;
/// `UDMABUF_FLAGS_CLOEXEC` from linux/udmabuf.h.
const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;

#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

fn page_size() -> usize {
    // SAFETY: a plain query of the process's page size.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    match usize::try_from(size) {
        Ok(size) if size > 0 => size,
        _ => 4096,
    }
}

type GbmCreateDevice = unsafe extern "C" fn(RawFd) -> *mut c_void;
type GbmDeviceDestroy = unsafe extern "C" fn(*mut c_void);
type GbmBoCreate = unsafe extern "C" fn(*mut c_void, u32, u32, u32, u32) -> *mut c_void;
type GbmBoCreateWithModifiers2 =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const u64, u32, u32) -> *mut c_void;
type GbmBoDestroy = unsafe extern "C" fn(*mut c_void);
type GbmBoGetFd = unsafe extern "C" fn(*mut c_void) -> RawFd;
type GbmBoGetPlaneCount = unsafe extern "C" fn(*mut c_void) -> i32;
type GbmBoGetFdForPlane = unsafe extern "C" fn(*mut c_void, i32) -> RawFd;
type GbmBoGetStride = unsafe extern "C" fn(*mut c_void) -> u32;
type GbmBoGetStrideForPlane = unsafe extern "C" fn(*mut c_void, i32) -> u32;
type GbmBoGetOffset = unsafe extern "C" fn(*mut c_void, i32) -> u32;
type GbmBoGetModifier = unsafe extern "C" fn(*mut c_void) -> u64;

/// The dynamically loaded `libgbm.so.1` entry points.
struct GbmApi {
    handle: *mut c_void,
    create_device: GbmCreateDevice,
    device_destroy: GbmDeviceDestroy,
    bo_create: GbmBoCreate,
    bo_create_with_modifiers2: Option<GbmBoCreateWithModifiers2>,
    bo_destroy: GbmBoDestroy,
    bo_get_fd: GbmBoGetFd,
    bo_get_plane_count: Option<GbmBoGetPlaneCount>,
    bo_get_fd_for_plane: Option<GbmBoGetFdForPlane>,
    bo_get_stride: GbmBoGetStride,
    bo_get_stride_for_plane: Option<GbmBoGetStrideForPlane>,
    bo_get_offset: GbmBoGetOffset,
    bo_get_modifier: GbmBoGetModifier,
}

// SAFETY: the dlopen handle is process-wide and only read/used by the
// allocator's serialised calls; the function pointers are thread-safe code
// addresses.
unsafe impl Send for GbmApi {}
// SAFETY: as above.
unsafe impl Sync for GbmApi {}

impl GbmApi {
    fn load() -> Option<Self> {
        // SAFETY: dlopen resolves the library for this process; the handle is
        // closed in `Drop`.
        let handle =
            unsafe { libc::dlopen(c"libgbm.so.1".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
        if handle.is_null() {
            log::debug!("nsh-render-linux: libgbm.so.1 is unavailable");
            return None;
        }
        let loaded = (|| -> Option<Self> {
            // SAFETY: the function pointers are loaded from `handle` and
            // only called with valid GBM arguments.
            unsafe {
                Some(Self {
                    handle,
                    create_device: symbol(handle, c"gbm_create_device")?,
                    device_destroy: symbol(handle, c"gbm_device_destroy")?,
                    bo_create: symbol(handle, c"gbm_bo_create")?,
                    bo_create_with_modifiers2: symbol(handle, c"gbm_bo_create_with_modifiers2"),
                    bo_destroy: symbol(handle, c"gbm_bo_destroy")?,
                    bo_get_fd: symbol(handle, c"gbm_bo_get_fd")?,
                    bo_get_plane_count: symbol(handle, c"gbm_bo_get_plane_count"),
                    bo_get_fd_for_plane: symbol(handle, c"gbm_bo_get_fd_for_plane"),
                    bo_get_stride: symbol(handle, c"gbm_bo_get_stride")?,
                    bo_get_stride_for_plane: symbol(handle, c"gbm_bo_get_stride_for_plane"),
                    bo_get_offset: symbol(handle, c"gbm_bo_get_offset")?,
                    bo_get_modifier: symbol(handle, c"gbm_bo_get_modifier")?,
                })
            }
        })();
        if loaded.is_none() {
            // SAFETY: `handle` is a live dlopen handle that will not escape.
            unsafe { libc::dlclose(handle) };
            log::debug!("nsh-render-linux: libgbm.so.1 lacks required entry points");
        }
        loaded
    }
}

impl Drop for GbmApi {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: this dlopen handle was opened in `load` and no loaded
            // function pointer is used after this drop.
            unsafe { libc::dlclose(self.handle) };
            self.handle = std::ptr::null_mut();
        }
    }
}

/// Resolves one symbol from `handle` as a function pointer `T`.
///
/// # Safety
///
/// `T` must be the exact function pointer type the symbol exports.
unsafe fn symbol<T: Copy>(handle: *mut c_void, name: &CStr) -> Option<T> {
    const { assert!(std::mem::size_of::<T>() == std::mem::size_of::<*mut c_void>()) };
    // SAFETY: `handle` is a live dlopen handle and `name` is NUL-terminated.
    let pointer = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if pointer.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees `T` matches the symbol's function type;
    // the const assertion above proves a function pointer fits in `pointer`.
    Some(unsafe { std::mem::transmute_copy(&pointer) })
}

/// A GBM device opened on one DRM render node.
struct GbmAllocator {
    /// The live `gbm_device *`; destroyed when the last reference drops.
    device: Mutex<Option<*mut c_void>>,
    /// The DRM render-node descriptor passed to `gbm_create_device`.
    /// `gbm_device_destroy` does not close it, so it is owned here and
    /// declared between `device` and `api` to drop after the device is
    /// destroyed and before `libgbm` is unloaded.
    _drm_fd: OwnedFd,
    api: GbmApi,
}

// SAFETY: access to the GBM device is serialised by the mutex and the BO
// handles are owned by the allocations that reference the allocator.
unsafe impl Send for GbmAllocator {}
// SAFETY: as above.
unsafe impl Sync for GbmAllocator {}

impl GbmAllocator {
    fn try_new() -> Option<Arc<Self>> {
        let api = GbmApi::load()?;
        for index in 128..136 {
            let path = CString::new(format!("/dev/dri/renderD{index}")).ok()?;
            // SAFETY: `path` is a valid C string; open returns a new fd or -1.
            let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
            if fd < 0 {
                continue;
            }
            // SAFETY: `fd` is a new descriptor owned here; `gbm_create_device`
            // borrows it and does not take ownership.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            // SAFETY: `fd` is a live DRM render-node descriptor.
            let device = unsafe { (api.create_device)(fd.as_raw_fd()) };
            if device.is_null() {
                // The closed `OwnedFd` closes the descriptor on drop.
                continue;
            }
            log::debug!("nsh-render-linux: opened GBM device {path:?}");
            return Some(Arc::new(Self {
                device: Mutex::new(Some(device)),
                _drm_fd: fd,
                api,
            }));
        }
        log::debug!("nsh-render-linux: no DRM render node accepted a GBM device");
        None
    }

    fn allocate(
        self: &Arc<Self>,
        width: u32,
        height: u32,
        fourcc: u32,
        modifiers: &[u64],
    ) -> Option<DmaBufSlot> {
        let guard = self
            .device
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let device = (*guard)?;
        let valid_modifiers: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|modifier| *modifier != crate::capabilities::DRM_FORMAT_MOD_INVALID)
            .collect();
        let mut bo = std::ptr::null_mut();
        if !valid_modifiers.is_empty()
            && let Some(create_with_modifiers) = self.api.bo_create_with_modifiers2
            && let Ok(count) = u32::try_from(valid_modifiers.len())
        {
            // SAFETY: `device` is live, `valid_modifiers` is a valid slice
            // for the call, and the returned BO is destroyed below.
            bo = unsafe {
                create_with_modifiers(
                    device,
                    width,
                    height,
                    fourcc,
                    valid_modifiers.as_ptr(),
                    count,
                    GBM_BO_USE_RENDERING,
                )
            };
        }
        if bo.is_null() {
            // SAFETY: `device` is live and the flags are valid GBM usage
            // bits; the returned BO is destroyed below.
            bo = unsafe {
                (self.api.bo_create)(
                    device,
                    width,
                    height,
                    fourcc,
                    GBM_BO_USE_RENDERING | GBM_BO_USE_LINEAR,
                )
            };
        }
        if bo.is_null() {
            log::debug!(
                "nsh-render-linux: gbm_bo_create failed for {width}x{height} fourcc {fourcc:#x}"
            );
            return None;
        }
        let result = (|| -> Option<(u64, Vec<DmaBufPlaneData>)> {
            // SAFETY: `bo` is a live BO; the optional entry points have
            // their documented signatures.
            let plane_count = unsafe {
                match self.api.bo_get_plane_count {
                    Some(get_plane_count) => get_plane_count(bo),
                    None => 1,
                }
            };
            if !(1..=4).contains(&plane_count) {
                log::debug!("nsh-render-linux: GBM BO reports {plane_count} planes");
                return None;
            }
            let plane_count_usize = usize::try_from(plane_count).ok()?;
            // SAFETY: `bo` is live.
            let modifier = unsafe { (self.api.bo_get_modifier)(bo) };
            if modifier == crate::capabilities::DRM_FORMAT_MOD_INVALID
                || (!modifiers.is_empty() && !modifiers.contains(&modifier))
            {
                log::debug!(
                    "nsh-render-linux: GBM BO modifier {modifier:#x} is invalid or not advertised \
                     by the display"
                );
                return None;
            }
            let mut planes = Vec::with_capacity(plane_count_usize);
            for index in 0..plane_count {
                // SAFETY: `bo` is live and `index` is a valid plane index.
                let mut raw_fd = unsafe {
                    match self.api.bo_get_fd_for_plane {
                        Some(get_fd_for_plane) => get_fd_for_plane(bo, index),
                        None if index == 0 => (self.api.bo_get_fd)(bo),
                        None => -1,
                    }
                };
                if raw_fd < 0 && plane_count == 1 && index == 0 {
                    // SAFETY: `bo` is live; older GBM only exposes the
                    // whole-BO descriptor accessor.
                    raw_fd = unsafe { (self.api.bo_get_fd)(bo) };
                }
                if raw_fd < 0 {
                    log::debug!("nsh-render-linux: GBM BO plane {index} has no fd");
                    return None;
                }
                // SAFETY: `raw_fd` is a new descriptor owned by this
                // allocation.
                let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
                // SAFETY: `bo` is live and `index` is a valid plane index.
                let offset = unsafe { (self.api.bo_get_offset)(bo, index) };
                // SAFETY: `bo` is live and `index` is a valid plane index.
                let stride = unsafe {
                    match self.api.bo_get_stride_for_plane {
                        Some(get_stride_for_plane) => get_stride_for_plane(bo, index),
                        None if index == 0 => (self.api.bo_get_stride)(bo),
                        None => 0,
                    }
                };
                if stride == 0 {
                    log::debug!("nsh-render-linux: GBM BO plane {index} has a zero stride");
                    return None;
                }
                planes.push(DmaBufPlaneData { fd, offset, stride });
            }
            Some((modifier, planes))
        })();
        let (modifier, planes) = match result {
            Some(parsed) => parsed,
            None => {
                // SAFETY: `device` is live and `guard` still serialises this
                // destruction with `GbmBo::drop` and `allocate`.
                unsafe { (self.api.bo_destroy)(bo) };
                return None;
            }
        };
        // Drop the device guard before wrapping the BO: `GbmBo::drop` locks
        // the same mutex.
        drop(guard);
        let bo_handle = GbmBo {
            allocator: Arc::clone(self),
            bo,
        };
        Some(DmaBufSlot {
            planes,
            modifier,
            _bo: Some(bo_handle),
        })
    }
}

impl Drop for GbmAllocator {
    fn drop(&mut self) {
        let device = self
            .device
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(device) = device {
            // SAFETY: the device is live and every BO referencing it has
            // dropped before the last allocator reference. GBM does not
            // close the DRM fd passed to `gbm_create_device`; `_drm_fd`
            // closes it after this call.
            unsafe { (self.api.device_destroy)(device) };
        }
    }
}

/// A live GBM BO, destroyed when its slot drops.
struct GbmBo {
    allocator: Arc<GbmAllocator>,
    bo: *mut c_void,
}

// SAFETY: the BO is exclusively owned by this slot and referenced through the
// logically immutable `bo` pointer; the allocator stays alive through the Arc.
unsafe impl Send for GbmBo {}
// SAFETY: as above.
unsafe impl Sync for GbmBo {}

impl Drop for GbmBo {
    fn drop(&mut self) {
        if !self.bo.is_null() {
            // Serialise BO destruction with allocation on the same GBM
            // device.
            let _guard = self
                .allocator
                .device
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            // SAFETY: `bo` was created by this allocator's device, which is
            // still alive through `self.allocator` and the guard, and is
            // destroyed once.
            unsafe { (self.allocator.api.bo_destroy)(self.bo) };
        }
    }
}

/// The `/dev/udmabuf` fallback allocator (headless, no DRM render node).
struct UdmabufAllocator {
    device: OwnedFd,
}

impl UdmabufAllocator {
    fn try_new() -> Option<Arc<Self>> {
        // SAFETY: a static NUL-terminated path; open returns a new fd or -1.
        let fd = unsafe { libc::open(c"/dev/udmabuf".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            log::debug!("nsh-render-linux: /dev/udmabuf is unavailable");
            return None;
        }
        // SAFETY: `fd` is a new descriptor owned here.
        let device = unsafe { OwnedFd::from_raw_fd(fd) };
        Some(Arc::new(Self { device }))
    }

    fn allocate(&self, width: u32, height: u32) -> Option<DmaBufSlot> {
        let stride = width.checked_mul(4)?;
        let tight = usize::try_from(stride)
            .ok()?
            .checked_mul(usize::try_from(height).ok()?)?;
        let page = page_size();
        let len = tight.checked_add(page - 1)? / page * page;
        if len == 0 {
            return None;
        }
        // SAFETY: static NUL-terminated name and valid memfd flags.
        let memfd = unsafe {
            libc::memfd_create(
                c"nsh-render-target-dmabuf".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if memfd < 0 {
            log::debug!(
                "nsh-render-linux: memfd_create failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        // SAFETY: `memfd` is a new descriptor owned here.
        let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
        // SAFETY: `memfd` is live; ftruncate sizes the backing file.
        if unsafe { libc::ftruncate(memfd.as_raw_fd(), libc::off_t::try_from(len).ok()?) } != 0 {
            log::debug!(
                "nsh-render-linux: ftruncate on the memfd failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        // SAFETY: `memfd` is live; sealing shrink pins the file size for
        // udmabuf, which rejects an unsealed memfd.
        if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
            log::debug!(
                "nsh-render-linux: sealing the memfd failed: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        let create = UdmabufCreate {
            memfd: u32::try_from(memfd.as_raw_fd()).ok()?,
            flags: UDMABUF_FLAGS_CLOEXEC,
            offset: 0,
            size: u64::try_from(len).ok()?,
        };
        let dmabuf = loop {
            // SAFETY: `device` is the open /dev/udmabuf descriptor and
            // `create` is a valid UDMABUF_CREATE request; success returns a
            // new fd.
            let dmabuf = unsafe { libc::ioctl(self.device.as_raw_fd(), UDMABUF_CREATE, &create) };
            if dmabuf >= 0 {
                break dmabuf;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            log::debug!("nsh-render-linux: UDMABUF_CREATE failed: {error}");
            return None;
        };
        // SAFETY: the ioctl returned a new descriptor owned here.
        let fd = unsafe { OwnedFd::from_raw_fd(dmabuf) };
        Some(DmaBufSlot {
            planes: vec![DmaBufPlaneData {
                fd,
                offset: 0,
                stride,
            }],
            modifier: DRM_FORMAT_MOD_LINEAR,
            _bo: None,
        })
    }
}

/// The allocator a DMA-BUF pool was built with.
enum DmaBufAllocator {
    Gbm(Arc<GbmAllocator>),
    Udmabuf(Arc<UdmabufAllocator>),
}

impl DmaBufAllocator {
    fn try_new() -> Option<Self> {
        if let Some(gbm) = GbmAllocator::try_new() {
            return Some(Self::Gbm(gbm));
        }
        if let Some(udmabuf) = UdmabufAllocator::try_new() {
            return Some(Self::Udmabuf(udmabuf));
        }
        None
    }

    fn allocate(
        &self,
        size: PhysicalSize,
        format: FrameFormat,
        alpha: AlphaMode,
        fourcc: Option<u32>,
        modifiers: &[u64],
    ) -> Option<DmaBufSlot> {
        match self {
            Self::Gbm(gbm) => {
                let primary_fourcc = crate::capabilities::fourcc_for_format(format)?;
                let fourcc = fourcc.unwrap_or(primary_fourcc);
                if let Some(slot) = gbm.allocate(size.width, size.height, fourcc, modifiers) {
                    return Some(slot);
                }
                if alpha == AlphaMode::Opaque {
                    let alternate =
                        if crate::capabilities::opaque_fourcc_for_format(format) == Some(fourcc) {
                            Some(primary_fourcc)
                        } else {
                            crate::capabilities::opaque_fourcc_for_format(format)
                        };
                    if let Some(alternate) = alternate
                        && alternate != fourcc
                    {
                        return gbm.allocate(size.width, size.height, alternate, modifiers);
                    }
                }
                None
            }
            Self::Udmabuf(udmabuf) => udmabuf.allocate(size.width, size.height),
        }
    }
}

struct DmaBufPlaneData {
    fd: OwnedFd,
    offset: u32,
    stride: u32,
}

struct DmaBufSlot {
    planes: Vec<DmaBufPlaneData>,
    modifier: u64,
    /// Keeps a GBM BO (and through it the GBM device) alive while the slot
    /// exists.
    _bo: Option<GbmBo>,
}

/// One slot of a generation: a lazily allocated RGBA8 buffer, checked out
/// while a lease or a queued delivery owns it.
struct Slot {
    borrowed: AtomicBool,
    pixels: Mutex<Option<Vec<u8>>>,
}

/// One generation's slots, built for one physical extent.
struct GenerationPool {
    generation: u64,
    size: PhysicalSize,
    padded_bytes_per_row: u32,
    bytes_per_slot: usize,
    format: FrameFormat,
    color_space: ColorSpace,
    alpha: AlphaMode,
    slots: Vec<Slot>,
    /// DMA-BUF slot storage; empty for the CPU pool.
    dma_slots: Vec<Option<DmaBufSlot>>,
    /// Keeps the allocator alive through the generation's DMA-BUF slots.
    _allocator: Option<Arc<DmaBufAllocator>>,
}

impl GenerationPool {
    fn new_cpu(
        generation: u64,
        size: PhysicalSize,
        slot_count: usize,
        alpha: AlphaMode,
    ) -> Option<Self> {
        let padded_bytes_per_row = size.width.checked_mul(4)?;
        let bytes_per_slot = usize::try_from(padded_bytes_per_row)
            .ok()?
            .checked_mul(usize::try_from(size.height).ok()?)?;
        let slots = (0..slot_count)
            .map(|_| Slot {
                borrowed: AtomicBool::new(false),
                // Allocated on first acquire so an unused slot costs no
                // backing memory after a resize.
                pixels: Mutex::new(None),
            })
            .collect();
        Some(Self {
            generation,
            size,
            padded_bytes_per_row,
            bytes_per_slot,
            format: FrameFormat::Rgba8,
            color_space: ColorSpace::Srgb,
            alpha,
            slots,
            dma_slots: Vec::new(),
            _allocator: None,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn new_dmabuf(
        generation: u64,
        size: PhysicalSize,
        slot_count: usize,
        format: FrameFormat,
        color_space: ColorSpace,
        alpha: AlphaMode,
        fourcc: Option<u32>,
        allocator: &Arc<DmaBufAllocator>,
        modifiers: &[u64],
    ) -> Option<Self> {
        let padded_bytes_per_row = size.width.checked_mul(4)?;
        let mut dma_slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let slot = allocator.allocate(size, format, alpha, fourcc, modifiers)?;
            dma_slots.push(Some(slot));
        }
        let slots = (0..slot_count)
            .map(|_| Slot {
                borrowed: AtomicBool::new(false),
                pixels: Mutex::new(None),
            })
            .collect();
        Some(Self {
            generation,
            size,
            padded_bytes_per_row,
            bytes_per_slot: 0,
            format,
            color_space,
            alpha,
            slots,
            dma_slots,
            _allocator: Some(Arc::clone(allocator)),
        })
    }

    fn acquire(&self) -> Option<usize> {
        for (index, slot) in self.slots.iter().enumerate() {
            if slot
                .borrowed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            return Some(index);
        }
        None
    }

    fn release(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.borrowed.store(false, Ordering::Release);
        }
    }
}

/// The state shared by the pool and its generations.
struct Inner {
    outlet: FrameOutlet,
    alive: Arc<AtomicBool>,
    format: FrameFormat,
    color_space: ColorSpace,
    alpha: AlphaMode,
    slot_count: usize,
    /// Present for a DMA-BUF pool; `None` for the CPU pool.
    allocator: Option<Arc<DmaBufAllocator>>,
    /// The DRM fourcc chosen for a DMA-BUF pool, if any.
    fourcc: Option<u32>,
    /// The display-advertised modifiers passed to the allocator.
    modifiers: Vec<u64>,
    state: Mutex<PoolState>,
}

struct PoolState {
    pool_generation: u64,
    size: PhysicalSize,
    current: Option<Arc<GenerationPool>>,
}

/// The Linux host-owned target pool.
#[derive(Clone)]
pub(crate) struct LinuxTargetPool {
    inner: Arc<Inner>,
}

impl LinuxTargetPool {
    fn slot_count(hint_slot_count: usize) -> usize {
        if hint_slot_count == 0 {
            TARGET_SLOTS
        } else {
            hint_slot_count
        }
        .clamp(MIN_TARGET_SLOTS, MAX_TARGET_SLOTS)
    }

    /// Builds a pool for `hint`'s depth at `size` (empty until the widget's
    /// first allocation) with the portable `Rgba8` CPU-pixel grant.
    ///
    /// The pool owns an independent liveness flag: shutting the pool down
    /// must not flip the host's own `alive` flag (the host's frame gate and
    /// presenter keep serving CPU readback frames after a DMA-BUF pool
    /// rejection or resize failure).
    pub(crate) fn new(hint: TargetHint, outlet: FrameOutlet) -> Self {
        let slot_count = Self::slot_count(hint.slot_count);
        Self {
            inner: Arc::new(Inner {
                outlet,
                alive: Arc::new(AtomicBool::new(true)),
                format: FrameFormat::Rgba8,
                // The CPU pool is always tightly packed RGBA8 sRGB, matching
                // the host snapshot layout Windows grants a CPU source; the
                // alpha mode follows the source's hint.
                color_space: ColorSpace::Srgb,
                alpha: hint.alpha,
                slot_count,
                allocator: None,
                fourcc: None,
                modifiers: Vec::new(),
                state: Mutex::new(PoolState {
                    pool_generation: 1,
                    size: PhysicalSize::default(),
                    current: None,
                }),
            }),
        }
    }

    /// Builds a host-owned DMA-BUF pool granting `format` when a GBM or
    /// `/dev/udmabuf` allocator is available; returns `None` otherwise so
    /// the host leaves the source on stage 1.
    pub(crate) fn try_new_dmabuf(
        hint: TargetHint,
        format: FrameFormat,
        alpha: AlphaMode,
        fourcc: u32,
        modifiers: &[u64],
        outlet: FrameOutlet,
    ) -> Option<Self> {
        // Only formats with a DMA-BUF fourcc can be allocated.
        let default_fourcc = crate::capabilities::fourcc_for_format(format)?;
        let fourcc = if fourcc == 0 { default_fourcc } else { fourcc };
        let allocator = DmaBufAllocator::try_new()?;
        if matches!(allocator, DmaBufAllocator::Udmabuf(_))
            && !modifiers.is_empty()
            && !modifiers.contains(&DRM_FORMAT_MOD_LINEAR)
        {
            // The udmabuf fallback is linear only: never hand out a modifier
            // the display does not advertise.
            return None;
        }
        // Probe one allocation so an allocator that opens but cannot create
        // the granted format/modifier does not leave the host with an
        // unusable pool that stalls a stage 2 source.
        drop(allocator.allocate(
            PhysicalSize::new(64, 64),
            format,
            alpha,
            Some(fourcc),
            modifiers,
        )?);
        let slot_count = Self::slot_count(hint.slot_count);
        Some(Self {
            inner: Arc::new(Inner {
                outlet,
                alive: Arc::new(AtomicBool::new(true)),
                format,
                color_space: ColorSpace::Srgb,
                alpha,
                slot_count,
                allocator: Some(Arc::new(allocator)),
                fourcc: Some(fourcc),
                modifiers: modifiers.to_vec(),
                state: Mutex::new(PoolState {
                    pool_generation: 1,
                    size: PhysicalSize::default(),
                    current: None,
                }),
            }),
        })
    }

    /// Whether this pool allocates DMA-BUF slots (rather than CPU pixels).
    pub(crate) fn is_dmabuf(&self) -> bool {
        self.inner.allocator.is_some()
    }

    /// Changes the physical extent, rebuilding the generation when it
    /// differs. An empty extent drops the active generation; the old
    /// generation stays alive through leases and frame deliveries.
    ///
    /// DMA-BUF generations are allocated outside the state mutex; a
    /// allocation failure returns an error so the host can report it and
    /// shut the pool down instead of stalling the source forever.
    pub(crate) fn resize(&self, size: PhysicalSize) -> Result<(), RenderError> {
        if !self.inner.alive.load(Ordering::Acquire) {
            return Ok(());
        }
        loop {
            let generation = {
                let state = self
                    .inner
                    .state
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !self.inner.alive.load(Ordering::Acquire) || size == state.size {
                    return Ok(());
                }
                state
                    .pool_generation
                    .checked_add(1)
                    .ok_or_else(|| RenderError::invalid("the target pool generation overflowed"))?
            };
            let new_pool: Option<Arc<GenerationPool>> = if size.is_empty() {
                None
            } else if let Some(allocator) = &self.inner.allocator {
                let pool = GenerationPool::new_dmabuf(
                    generation,
                    size,
                    self.inner.slot_count,
                    self.inner.format,
                    self.inner.color_space,
                    self.inner.alpha,
                    self.inner.fourcc,
                    allocator,
                    &self.inner.modifiers,
                )
                .ok_or_else(|| {
                    RenderError::unavailable(format!(
                        "cannot allocate a {}x{} Linux DMA-BUF target generation",
                        size.width, size.height
                    ))
                })?;
                Some(Arc::new(pool))
            } else {
                let pool = GenerationPool::new_cpu(
                    generation,
                    size,
                    self.inner.slot_count,
                    self.inner.alpha,
                )
                .ok_or_else(|| {
                    RenderError::unavailable(format!(
                        "cannot allocate a {}x{} Linux CPU target generation",
                        size.width, size.height
                    ))
                })?;
                Some(Arc::new(pool))
            };
            let mut state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if !self.inner.alive.load(Ordering::Acquire) {
                return Ok(());
            }
            if state.size == size {
                // Another resize installed the same extent while this one
                // was allocating; the redundant pool drops here.
                return Ok(());
            }
            if state.pool_generation + 1 == generation {
                state.pool_generation = generation;
                state.size = size;
                state.current = new_pool;
                return Ok(());
            }
            // Another resize advanced the generation while allocating:
            // retry against the new state.
        }
    }

    /// Tears the pool down: no later acquire hands out a slot and a
    /// submitted target is released instead of presented.
    pub(crate) fn shutdown(&self) {
        self.inner.alive.store(false, Ordering::Release);
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.current = None;
    }
}

impl Targets for LinuxTargetPool {
    fn description(&self) -> TargetDescription {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        TargetDescription::new(
            state.pool_generation,
            state.size,
            self.inner.format,
            self.inner.color_space,
            self.inner.alpha,
            1,
            self.inner.slot_count,
        )
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
        if !self.inner.alive.load(Ordering::Acquire) {
            return None;
        }
        let pool = {
            let state = self
                .inner
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.current.clone()?
        };
        let slot = pool.acquire()?;
        let pixels = if pool.dma_slots.is_empty() {
            pool.slots[slot]
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take()
                .unwrap_or_else(|| vec![0; pool.bytes_per_slot])
        } else {
            Vec::new()
        };
        Some(AcquiredTarget::new(
            pool.generation,
            slot,
            pool.size,
            Box::new(SlotLease {
                pool,
                slot,
                pixels,
                outlet: self.inner.outlet.clone(),
                alive: self.inner.alive.clone(),
            }),
        ))
    }
}

/// One acquired slot's lease: exposes the buffer or DMA-BUF planes and hands
/// the finished frame to the host's outlet.
struct SlotLease {
    pool: Arc<GenerationPool>,
    slot: usize,
    pixels: Vec<u8>,
    outlet: FrameOutlet,
    alive: Arc<AtomicBool>,
}

impl SlotLease {
    /// Returns the buffer and frees the slot without submitting a frame.
    fn return_unused(mut self) {
        if !self.pixels.is_empty() {
            *self.pool.slots[self.slot]
                .pixels
                .lock()
                .unwrap_or_else(|error| error.into_inner()) =
                Some(std::mem::take(&mut self.pixels));
        }
        self.pool.release(self.slot);
    }
}

impl TargetLease for SlotLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        if self.pool.dma_slots.is_empty() {
            return TargetHandle::CpuPixels {
                bytes: &mut self.pixels,
                padded_bytes_per_row: self.pool.padded_bytes_per_row,
            };
        }
        let Some(slot) = self.pool.dma_slots.get(self.slot).and_then(Option::as_ref) else {
            return TargetHandle::DmaBuf {
                planes: [None; 4],
                plane_count: 0,
                modifier: 0,
            };
        };
        let mut planes = [None; 4];
        let mut plane_count = 0;
        for (index, plane) in slot.planes.iter().take(4).enumerate() {
            planes[index] = Some(TargetDmaBufPlane {
                fd: plane.fd.as_fd(),
                offset: plane.offset,
                stride: plane.stride,
            });
            plane_count += 1;
        }
        TargetHandle::DmaBuf {
            planes,
            plane_count,
            modifier: slot.modifier,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let mut this = *self;
        let source_generation = completion.source_generation;
        if !this.alive.load(Ordering::Acquire) {
            this.pool.release(this.slot);
            return Ok(());
        }
        if this.pool.dma_slots.is_empty() {
            if !matches!(completion.sync, TargetSync::Ready) {
                this.return_unused();
                return Err(RenderError::invalid(
                    "the Linux CPU target pool accepts only a synchronously ready target",
                ));
            }
            let pixels = std::mem::take(&mut this.pixels);
            if pixels.is_empty() {
                this.pool.release(this.slot);
                return Err(RenderError::invalid("the target lease lost its pixels"));
            }
            this.outlet.set_generation(source_generation);
            let size = this.pool.size;
            let pool = Arc::clone(&this.pool);
            let slot = this.slot;
            let frame = Frame::Readback(RenderFrame::uploaded(pixels, size));
            this.outlet
                .present_with_hooks(frame, move || pool.release(slot), || {});
            return Ok(());
        }
        let sync_fd = match completion.sync {
            TargetSync::Ready => None,
            TargetSync::SyncFd(fd) => Some(fd),
            #[allow(unreachable_patterns)]
            _ => {
                this.pool.release(this.slot);
                return Err(RenderError::invalid(
                    "the Linux DMA-BUF target pool accepts Ready or SyncFd targets",
                ));
            }
        };
        let built = (|| -> Result<(Vec<DmaBufPlane>, u64), RenderError> {
            let Some(slot_data) = this.pool.dma_slots.get(this.slot).and_then(Option::as_ref)
            else {
                return Err(RenderError::invalid("the DMA-BUF target slot is missing"));
            };
            let mut planes = Vec::with_capacity(slot_data.planes.len());
            for plane in &slot_data.planes {
                let fd = plane.fd.try_clone().map_err(|error| {
                    RenderError::new(
                        codes::DEVICE_LOST,
                        format!("cannot duplicate the DMA-BUF slot descriptor: {error}"),
                    )
                })?;
                planes.push(DmaBufPlane::new(fd, plane.offset, plane.stride));
            }
            Ok((planes, slot_data.modifier))
        })();
        let (planes, modifier) = match built {
            Ok(built) => built,
            Err(error) => {
                this.pool.release(this.slot);
                return Err(error);
            }
        };
        let frame = match DmaBufFrame::new(
            this.pool.size,
            this.pool.format,
            this.pool.color_space,
            this.pool.alpha,
            modifier,
            planes,
        ) {
            Ok(frame) => frame,
            Err(error) => {
                this.pool.release(this.slot);
                return Err(error);
            }
        };
        let frame = match sync_fd {
            Some(sync_fd) => frame.with_sync_fd(sync_fd),
            None => frame,
        };
        this.outlet.set_generation(source_generation);
        let pool = Arc::clone(&this.pool);
        let slot = this.slot;
        this.outlet
            .present_with_hooks(Frame::DmaBuf(frame), move || pool.release(slot), || {});
        Ok(())
    }

    fn release(self: Box<Self>) {
        (*self).return_unused();
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;

    use nsh_render_core::{
        AcquiredTarget, FrameDelivery, FrameSink, PhysicalSize, TargetCompletion, TargetHandle,
        Targets,
    };

    use super::*;

    /// The slot depth the concurrent stress tests exercise.
    const SLOTS: usize = 3;

    fn pool(slots: usize) -> (LinuxTargetPool, Arc<Mutex<Option<FrameDelivery>>>) {
        let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
        let sink: FrameSink = {
            let delivery = delivery.clone();
            Arc::new(move |incoming: FrameDelivery| {
                *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
            })
        };
        let outlet = FrameOutlet::new(sink);
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            slots,
        );
        let pool = LinuxTargetPool::new(hint, outlet);
        pool.resize(PhysicalSize::new(4, 2))
            .expect("a CPU pool resize");
        (pool, delivery)
    }

    fn dmabuf_pool(slots: usize) -> Option<(LinuxTargetPool, Arc<Mutex<Option<FrameDelivery>>>)> {
        let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
        let sink: FrameSink = {
            let delivery = delivery.clone();
            Arc::new(move |incoming: FrameDelivery| {
                *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
            })
        };
        let outlet = FrameOutlet::new(sink);
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            slots,
        );
        let pool = LinuxTargetPool::try_new_dmabuf(
            hint,
            FrameFormat::Rgba8,
            AlphaMode::Opaque,
            crate::capabilities::fourcc_for_format(FrameFormat::Rgba8)?,
            &[],
            outlet,
        )?;
        pool.resize(PhysicalSize::new(64, 48))
            .expect("a DMA-BUF pool resize");
        Some((pool, delivery))
    }

    #[test]
    fn a_cpu_target_uploads_its_pixels_and_frees_the_slot_after_presentation() {
        let (pool, delivery) = pool(2);
        assert_eq!(pool.description().size, PhysicalSize::new(4, 2));
        assert_eq!(pool.description().format, FrameFormat::Rgba8);
        let mut target = pool.acquire().expect("a free slot");
        assert_eq!(target.size(), PhysicalSize::new(4, 2));
        match target.handle() {
            TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } => {
                assert_eq!(padded_bytes_per_row, 16);
                assert_eq!(bytes.len(), 32);
                bytes[..4].copy_from_slice(&[1, 2, 3, 255]);
            }
            _ => panic!("a Linux CPU pool hands out CpuPixels"),
        }
        target
            .submit(TargetCompletion::ready(1))
            .expect("a submitted target");
        // Both slots are out: one queued in its delivery, one held here.
        let second = pool.acquire().expect("a second free slot");
        assert!(pool.acquire().is_none());
        let queued = delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("a delivered frame");
        let Frame::Readback(frame) = &queued.frame else {
            panic!("a CPU target presents a readback frame");
        };
        assert!(frame.is_uploaded());
        assert_eq!(frame.size, PhysicalSize::new(4, 2));
        assert_eq!(frame.pixels[..4], [1, 2, 3, 255]);
        drop(queued);
        drop(second);
        let reclaimed = pool.acquire().expect("the slot is free after presentation");
        drop(reclaimed);
    }

    #[test]
    fn resize_bumps_the_generation_and_shutdown_rejects_acquire() {
        let (pool, _delivery) = pool(2);
        let first = pool.description().pool_generation;
        pool.resize(PhysicalSize::new(8, 4))
            .expect("a resized CPU pool");
        let resized = pool.description();
        assert_eq!(resized.size, PhysicalSize::new(8, 4));
        assert!(resized.pool_generation > first);
        pool.shutdown();
        assert!(pool.acquire().is_none());
    }

    #[test]
    fn the_pool_grants_srgb_and_the_hints_alpha() {
        let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
        let outlet = FrameOutlet::new(Arc::new(move |incoming: FrameDelivery| {
            *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
        }));
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Linear,
            AlphaMode::Premultiplied,
            2,
        );
        let pool = LinuxTargetPool::new(hint, outlet);
        let description = pool.description();
        assert_eq!(description.color_space, ColorSpace::Srgb);
        assert_eq!(description.alpha, AlphaMode::Premultiplied);
    }

    #[test]
    fn try_new_dmabuf_rejects_formats_without_a_dmabuf_layout() {
        let delivery: Arc<Mutex<Option<FrameDelivery>>> = Arc::new(Mutex::new(None));
        let outlet = FrameOutlet::new(Arc::new(move |incoming: FrameDelivery| {
            *delivery.lock().unwrap_or_else(|e| e.into_inner()) = Some(incoming);
        }));
        let hint = TargetHint::new(
            FrameFormat::Rgba16Float,
            ColorSpace::Hdr,
            AlphaMode::Opaque,
            2,
        );
        assert!(
            LinuxTargetPool::try_new_dmabuf(
                hint,
                FrameFormat::Rgba16Float,
                AlphaMode::Opaque,
                0,
                &[],
                outlet,
            )
            .is_none()
        );
    }

    #[test]
    fn a_dmabuf_target_grants_planes_and_presents_after_release() {
        let Some((pool, delivery)) = dmabuf_pool(2) else {
            eprintln!(
                "skipping DMA-BUF target pool test: neither GBM nor /dev/udmabuf is available"
            );
            return;
        };
        let mut target = pool.acquire().expect("a free DMA-BUF slot");
        assert_eq!(target.size(), PhysicalSize::new(64, 48));
        let (expected_planes, expected_modifier) = match target.handle() {
            TargetHandle::DmaBuf {
                planes,
                plane_count,
                modifier,
            } => {
                assert!((1..=4).contains(&plane_count), "{plane_count}");
                for (index, slot) in planes.iter().take(plane_count).enumerate() {
                    let plane = slot.expect("a live plane");
                    if index == 0 || modifier == 0 {
                        assert!(plane.stride >= 64 * 4, "stride {}", plane.stride);
                    } else {
                        assert!(plane.stride > 0, "auxiliary plane stride {}", plane.stride);
                    }
                    // SAFETY: the plane fd is borrowed and live; F_GETFD is
                    // a plain descriptor query.
                    assert!(unsafe { libc::fcntl(plane.fd.as_raw_fd(), libc::F_GETFD) } >= 0);
                }
                (plane_count, modifier)
            }
            _ => panic!("a Linux DMA-BUF pool hands out DmaBuf"),
        };
        target
            .submit(TargetCompletion::ready(1))
            .expect("a submitted DMA-BUF target");
        let second = pool.acquire().expect("a second free slot");
        assert!(pool.acquire().is_none());
        let queued = delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("a delivered DMA-BUF frame");
        let Frame::DmaBuf(frame) = &queued.frame else {
            panic!("a DMA-BUF target presents a DMA-BUF frame");
        };
        assert_eq!(frame.size(), PhysicalSize::new(64, 48));
        assert_eq!(frame.format(), FrameFormat::Rgba8);
        assert_eq!(frame.modifier(), expected_modifier);
        assert_eq!(frame.planes().len(), expected_planes);
        assert!(frame.sync_fd().is_none());
        drop(queued);
        drop(second);
        let reclaimed = pool.acquire().expect("the slot is free after presentation");
        drop(reclaimed);
        pool.shutdown();
    }

    #[test]
    fn a_dmabuf_target_submission_forwards_its_sync_fd() {
        let Some((pool, delivery)) = dmabuf_pool(2) else {
            eprintln!("skipping DMA-BUF sync-fd test: neither GBM nor /dev/udmabuf is available");
            return;
        };
        let target = pool.acquire().expect("a free DMA-BUF slot");
        let (stream, _peer) = UnixStream::pair().expect("socket pair");
        let sync_fd = stream
            .as_fd()
            .try_clone_to_owned()
            .expect("duplicate the sync fd");
        target
            .submit(TargetCompletion::sync_fd(7, sync_fd))
            .expect("a submitted DMA-BUF target with a sync fd");
        let queued = delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("a delivered DMA-BUF frame");
        let Frame::DmaBuf(frame) = &queued.frame else {
            panic!("a DMA-BUF target presents a DMA-BUF frame");
        };
        assert_eq!(queued.generation(), 7);
        assert!(
            frame.sync_fd().is_some(),
            "the submitted sync fd reaches the presenter"
        );
        drop(queued);
        assert!(pool.acquire().is_some());
        pool.shutdown();
    }

    /// A frame outlet whose presenter drops each delivery at once, so a
    /// submitted lease's slot returns before the submission returns.
    fn dropping_outlet() -> FrameOutlet {
        let sink: FrameSink = Arc::new(|_delivery: FrameDelivery| {});
        FrameOutlet::new(sink)
    }

    /// Exercises `target` as a source would: validates its handle shape,
    /// then drops it unsubmitted or submits it ready / with a sync fd.
    fn exercise_target(
        mut target: AcquiredTarget,
        worker: usize,
        iteration: usize,
        slots: usize,
        sizes: &[PhysicalSize],
        dmabuf: bool,
    ) {
        let generation = target.pool_generation();
        let slot = target.slot_index();
        let size = target.size();
        assert!(
            generation >= 1,
            "target generation {generation} starts at 1"
        );
        assert!(
            slot < slots,
            "slot {slot} is outside the pool depth {slots}"
        );
        assert!(
            !size.is_empty(),
            "an acquired target has a non-empty extent"
        );
        assert!(
            sizes.contains(&size),
            "target extent {size:?} is not one the pool was resized to"
        );
        {
            let handle = target.handle();
            match handle {
                TargetHandle::CpuPixels {
                    bytes,
                    padded_bytes_per_row,
                } => {
                    assert!(!dmabuf, "a CPU pool handed out CpuPixels");
                    assert!(padded_bytes_per_row >= size.width * 4);
                    let expected = padded_bytes_per_row as usize * size.height as usize;
                    assert_eq!(bytes.len(), expected, "the CPU slot layout disagrees");
                    if let Some(first) = bytes.first_mut() {
                        *first = worker as u8;
                    }
                }
                TargetHandle::DmaBuf {
                    planes,
                    plane_count,
                    ..
                } => {
                    assert!(dmabuf, "a DMA-BUF pool handed out DmaBuf");
                    assert!(
                        (1..=4).contains(&plane_count),
                        "a DMA-BUF target has 1..=4 planes, not {plane_count}"
                    );
                    for plane in planes.iter().take(plane_count) {
                        let Some(plane) = plane else {
                            panic!("a live DMA-BUF plane is missing");
                        };
                        assert!(plane.stride > 0, "a DMA-BUF plane has a zero stride");
                    }
                }
                _ => panic!("a Linux target pool handed out an unexpected handle"),
            }
        }
        match (worker + iteration) % 3 {
            // Drop the lease without submitting: the slot must return.
            0 => drop(target),
            1 => {
                let result = target.submit(TargetCompletion::ready(1));
                assert!(
                    result.is_ok(),
                    "a ready target submission failed: {result:?}"
                );
            }
            _ => {
                if dmabuf {
                    let (stream, _peer) = UnixStream::pair().expect("socket pair");
                    let sync_fd = stream
                        .as_fd()
                        .try_clone_to_owned()
                        .expect("duplicate the sync fd");
                    let result = target.submit(TargetCompletion::sync_fd(1, sync_fd));
                    assert!(
                        result.is_ok(),
                        "a sync-fd target submission failed: {result:?}"
                    );
                } else {
                    let result = target.submit(TargetCompletion::ready(1));
                    assert!(
                        result.is_ok(),
                        "a ready CPU target submission failed: {result:?}"
                    );
                }
            }
        }
    }

    /// Runs concurrent acquires, submissions and drops against rapid
    /// resizes, asserting no worker is starved, every resize installs a
    /// monotonically bumped generation and shutdown closes cleanly.
    fn exercise_concurrent_resizes(
        pool: LinuxTargetPool,
        sizes: &[PhysicalSize],
        workers: usize,
        resizes: usize,
        dmabuf: bool,
    ) {
        use std::{
            sync::{Barrier, atomic::AtomicUsize},
            thread,
            time::{Duration, Instant},
        };

        struct DoneGuard<'a>(&'a AtomicBool);
        impl Drop for DoneGuard<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let pool = &pool;
        let done = AtomicBool::new(false);
        let operations = AtomicUsize::new(0);
        let barrier = Barrier::new(workers + 1);
        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(workers);
            for worker in 0..workers {
                let done = &done;
                let operations = &operations;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    let deadline = Instant::now() + Duration::from_secs(20);
                    let mut iteration = 0usize;
                    loop {
                        let finished = done.load(Ordering::Acquire);
                        let target = loop {
                            match pool.acquire() {
                                Some(target) => break target,
                                None => {
                                    assert!(
                                        Instant::now() < deadline,
                                        "worker {worker} was starved of a free slot"
                                    );
                                    thread::sleep(Duration::from_micros(100));
                                }
                            }
                        };
                        exercise_target(target, worker, iteration, SLOTS, sizes, dmabuf);
                        operations.fetch_add(1, Ordering::SeqCst);
                        iteration += 1;
                        // Every worker takes one more lease after the resizer
                        // finished, proving the final generation still serves.
                        if finished {
                            break;
                        }
                        thread::sleep(Duration::from_micros(100));
                    }
                }));
            }

            // Even an unexpected panic in the resizer must stop the
            // workers, or `thread::scope` would wait on them forever.
            let _done = DoneGuard(&done);
            barrier.wait();
            assert_eq!(pool.description().size, sizes[0]);
            for index in 0..resizes {
                let size = sizes[(index + 1) % sizes.len()];
                let before = pool.description();
                assert_ne!(
                    size, before.size,
                    "the resize sequence must change the extent every call"
                );
                let result = pool.resize(size);
                assert!(result.is_ok(), "resize {index} failed: {result:?}");
                let after = pool.description();
                assert_eq!(after.size, size, "resize {index} installed its extent");
                assert_eq!(
                    after.pool_generation,
                    before.pool_generation + 1,
                    "resize {index} must bump the pool generation by one"
                );
                assert_eq!(after.slot_count, SLOTS, "the slot count is unchanged");
                thread::sleep(Duration::from_millis(1));
            }
            done.store(true, Ordering::Release);
            for handle in handles {
                assert!(
                    handle.join().is_ok(),
                    "a concurrent resize stress worker panicked"
                );
            }
        });

        assert!(
            operations.load(Ordering::SeqCst) >= workers,
            "every worker must complete at least one acquire"
        );
        pool.shutdown();
        assert!(
            pool.acquire().is_none(),
            "shutdown rejects further acquires"
        );
        let result = pool.resize(sizes[0]);
        assert!(result.is_ok(), "resize after shutdown failed: {result:?}");
        assert!(pool.acquire().is_none());
    }

    #[test]
    fn cpu_pool_concurrent_resize_wraparound_and_release_stress() {
        let sizes = [
            PhysicalSize::new(8, 6),
            PhysicalSize::new(12, 10),
            PhysicalSize::new(6, 14),
            PhysicalSize::new(16, 8),
        ];
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            SLOTS,
        );
        let pool = LinuxTargetPool::new(hint, dropping_outlet());
        let result = pool.resize(sizes[0]);
        assert!(
            result.is_ok(),
            "a CPU stress pool resize failed: {result:?}"
        );
        exercise_concurrent_resizes(pool, &sizes, 4, 32, false);
    }

    #[test]
    fn dmabuf_pool_concurrent_resize_wraparound_and_release_stress() {
        let sizes = [
            PhysicalSize::new(32, 24),
            PhysicalSize::new(40, 32),
            PhysicalSize::new(24, 40),
            PhysicalSize::new(48, 28),
        ];
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            SLOTS,
        );
        let Some(fourcc) = crate::capabilities::fourcc_for_format(FrameFormat::Rgba8) else {
            eprintln!("skipping DMA-BUF stress test: RGBA8 has no DMA-BUF fourcc");
            return;
        };
        let Some(pool) = LinuxTargetPool::try_new_dmabuf(
            hint,
            FrameFormat::Rgba8,
            AlphaMode::Opaque,
            fourcc,
            &[],
            dropping_outlet(),
        ) else {
            eprintln!("skipping DMA-BUF stress test: neither GBM nor /dev/udmabuf is available");
            return;
        };
        if let Err(error) = pool.resize(sizes[0]) {
            eprintln!("skipping DMA-BUF stress test: initial resize failed: {error}");
            return;
        }
        exercise_concurrent_resizes(pool, &sizes, 4, 16, true);
    }
}
