//! The Vulkan source's renderer, headless: one frame through the same code
//! path the view loop uses, with no window and no presenter.
//!
//! The macOS CI runner has no MoltenVK, and a developer may have no loader
//! installed at all, so a missing loader or device skips the frame test
//! instead of failing it. The format conversion is pure CPU work and always
//! runs.

#![cfg(any(target_os = "macos", target_os = "windows", target_os = "linux"))]

use ash::vk;
use nsh_render::PhysicalSize;
use nsh_vulkan_source_native::renderer::{VulkanRenderer, rgba8_from, vulkan_available};

#[test]
fn one_frame_is_the_triangle_not_the_clear() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new(size).expect("a device after vulkan_available");
    assert_eq!(renderer.size(), size);

    let pixels = renderer
        .render(std::f32::consts::FRAC_PI_6)
        .expect("one frame");
    assert_eq!(pixels.len(), 96 * 64 * 4, "tightly packed RGBA8");

    // The clear colour rules the corners; the triangle covers the centre,
    // whatever its rotation.
    let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
    let centre = (32 * 96 + 48) * 4;
    assert_ne!(
        pixels[centre..centre + 4],
        background,
        "the triangle is drawn over the clear colour"
    );
    let painted = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel != background)
        .count();
    assert!(
        painted > (96 * 64) / 20,
        "the triangle covers a visible share of the frame ({painted} px)"
    );
}

#[test]
fn bgra_readback_is_reordered_to_rgba() {
    let mut bgra = [10u8, 20, 30, 255];
    rgba8_from(vk::Format::B8G8R8A8_UNORM, &mut bgra).expect("BGRA8 converts");
    assert_eq!(bgra, [30, 20, 10, 255], "red and blue swap");

    let mut rgba = [1u8, 2, 3, 4];
    rgba8_from(vk::Format::R8G8B8A8_UNORM, &mut rgba).expect("RGBA8 passes through");
    assert_eq!(rgba, [1, 2, 3, 4]);

    let mut other = [0u8; 4];
    assert!(
        rgba8_from(vk::Format::R16G16B16A16_SFLOAT, &mut other).is_err(),
        "an unknown format is an error, not a silent wrong colour"
    );
}

#[test]
fn a_zero_sized_target_is_rejected() {
    // No loader needed: the constructor rejects the size first.
    assert!(VulkanRenderer::new(PhysicalSize::default()).is_err());
}

/// The zero-copy path: the frame is rendered into an IOSurface-backed
/// MoltenVK image and read back here only as the test's own probe.
#[cfg(target_os = "macos")]
#[test]
fn a_surface_frame_is_metal_backed_and_holds_the_triangle() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new_surface(size).expect("an IOSurface-backed device");
    assert_eq!(renderer.size(), size);
    let frame = renderer
        .render_surface(std::f32::consts::FRAC_PI_6)
        .expect("one surface frame")
        .expect("a free IOSurface slot");
    assert_eq!(frame.size, size);

    let pixels = renderer.surface_pixels().expect("the surface pixels");
    assert_eq!(pixels.len(), 96 * 64 * 4, "tightly packed RGBA8");
    let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
    let centre = (32 * 96 + 48) * 4;
    assert_ne!(
        pixels[centre..centre + 4],
        background,
        "the triangle is drawn over the clear colour"
    );
    let painted = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| **pixel != background)
        .count();
    assert!(
        painted > (96 * 64) / 20,
        "the triangle covers a visible share of the frame ({painted} px)"
    );
}

/// The source promises the host a Metal surface on Apple, not a readback:
/// the host reads this declaration before paying for a handoff.
#[cfg(target_os = "macos")]
#[test]
fn the_source_declares_iosurface_frames() {
    use nsh_render::{FrameKinds, PresentMode, Renderer};

    let capabilities = nsh_vulkan_source_native::Vulkan::default().capabilities();
    assert!(
        capabilities.kinds.contains(FrameKinds::IOSURFACE),
        "the source offers IOSurface frames: {:?}",
        capabilities.kinds
    );
    assert_eq!(capabilities.preferred, PresentMode::IoSurface);
}

/// The Windows zero-copy path: the frame is a shared D3D12 texture the host
/// opens through the pool's NT handles. Runs on a Windows machine; the
/// cross-check at least compiles it.
#[cfg(target_os = "windows")]
#[test]
fn a_shared_frame_is_a_d3d12_texture_handle() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }

    let size = PhysicalSize::new(96, 64);
    let mut renderer = VulkanRenderer::new_shared(size).expect("a shared-texture device");
    assert_eq!(renderer.size(), size);
    let frame = renderer
        .render_shared(std::f32::consts::FRAC_PI_6)
        .expect("one shared frame")
        .expect("a free shared slot");
    assert_eq!(frame.size, size);
    assert!(frame.value > 0, "the produced fence carries a value");
    assert!(frame.slot < nsh_render::TARGET_SLOTS, "a pooled slot");
    assert!(
        !renderer.shared_unsupported(),
        "the host has not refused the pool"
    );
}

/// Stage 2 on macOS: a real `IOSurface`-backed `Targets` pool, two slots and
/// one resize. The renderer imports each slot into MoltenVK, draws into it
/// and submits it back; this test locks the host surfaces afterwards and
/// checks the triangle actually landed there.
#[cfg(target_os = "macos")]
mod stage2_apple {
    use std::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::{Arc, Mutex};

    use ash::vk;
    use nsh_render::{
        AcquiredTarget, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
        TargetCompletion, TargetDescription, TargetHandle, TargetLease, TargetSync, Targets,
    };
    use nsh_vulkan_source_native::renderer::{VulkanRenderer, rgba8_from, vulkan_available};
    use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
    use objc2_io_surface::{
        IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
        kIOSurfaceColorSpace, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
    };

    /// The `BGRA` IOSurface pixel format.
    const BGRA: i32 = 0x4247_5241;

    /// A retained IOSurface the pool hands out.
    struct Surface(CFRetained<IOSurfaceRef>);

    // SAFETY: an IOSurface is reference counted and CFRetain/CFRelease are
    // thread-safe; the pool only reads the retained pointer.
    unsafe impl Send for Surface {}
    // SAFETY: shared access only reads the retained pointer.
    unsafe impl Sync for Surface {}

    impl Surface {
        fn new(size: PhysicalSize) -> Self {
            let width = size.width as usize;
            let height = size.height as usize;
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
                CFNumber::new_i32(BGRA),
            ];
            let values: Vec<&CFType> = numbers.iter().map(|number| number.as_ref()).collect();
            let properties = CFDictionary::<CFString, CFType>::from_slices(&keys, &values);
            // SAFETY: the dictionary holds IOSurface properties with CFNumber
            // values.
            let surface = unsafe { IOSurfaceRef::new(properties.as_opaque()) }
                .expect("an IOSurface for the stage 2 pool");
            let srgb = CFString::from_static_str("kCGColorSpaceSRGB");
            // SAFETY: the sRGB name is a valid IOSurface color-space value.
            unsafe { surface.set_value(kIOSurfaceColorSpace, srgb.as_ref()) };
            Self(surface)
        }

        fn ptr(&self) -> NonNull<c_void> {
            NonNull::new(self.0.as_ref() as *const IOSurfaceRef as *mut c_void)
                .expect("a retained IOSurface is never null")
        }

        /// Locks the surface and copies tightly packed RGBA8 out of it.
        fn pixels(&self, size: PhysicalSize) -> Vec<u8> {
            let row = self.0.bytes_per_row();
            let mut seed = 0_u32;
            let options = IOSurfaceLockOptions::ReadOnly;
            // SAFETY: a live surface locked read-only for the copy.
            let locked = unsafe { self.0.lock(options, &mut seed) };
            assert_eq!(locked, 0, "IOSurfaceLock");
            let base = self.0.base_address().as_ptr().cast::<u8>();
            let tight = size.width as usize * 4;
            let mut pixels = vec![0_u8; tight * size.height as usize];
            // SAFETY: the lock guarantees `row` readable bytes per row and
            // the base addresses `row * height` readable bytes.
            unsafe {
                for (index, target) in pixels.chunks_exact_mut(tight).enumerate() {
                    let source = std::slice::from_raw_parts(base.add(index * row), tight);
                    target.copy_from_slice(source);
                }
                let unlocked = self.0.unlock(options, &mut seed);
                assert_eq!(unlocked, 0, "IOSurfaceUnlock");
            }
            rgba8_from(vk::Format::B8G8R8A8_UNORM, &mut pixels).expect("BGRA8 converts");
            pixels
        }
    }

    struct Slot {
        surface: Surface,
        generation: u64,
        borrowed: bool,
    }

    struct PoolState {
        description: TargetDescription,
        slots: Vec<Slot>,
    }

    struct PoolInner {
        state: Mutex<PoolState>,
        submissions: Mutex<Vec<TargetCompletion>>,
    }

    struct Pool {
        inner: Arc<PoolInner>,
    }

    impl Pool {
        fn new(size: PhysicalSize, slot_count: usize) -> Self {
            let description = TargetDescription::new(
                1,
                size,
                FrameFormat::Bgra8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                1,
                slot_count,
            );
            Self {
                inner: Arc::new(PoolInner {
                    state: Mutex::new(PoolState {
                        description,
                        slots: Self::slots(size, 1, slot_count),
                    }),
                    submissions: Mutex::new(Vec::new()),
                }),
            }
        }

        fn slots(size: PhysicalSize, generation: u64, count: usize) -> Vec<Slot> {
            (0..count)
                .map(|_| Slot {
                    surface: Surface::new(size),
                    generation,
                    borrowed: false,
                })
                .collect()
        }

        /// Rebuilds every slot at `size`, bumping the pool generation.
        fn resize(&self, size: PhysicalSize) {
            let mut state = self.inner.state.lock().expect("pool state");
            let generation = state.description.pool_generation + 1;
            let count = state.description.slot_count;
            state.description.pool_generation = generation;
            state.description.size = size;
            state.slots = Self::slots(size, generation, count);
        }

        /// The pixels of `slot` in its current generation.
        fn pixels(&self, slot: usize, size: PhysicalSize) -> Vec<u8> {
            let state = self.inner.state.lock().expect("pool state");
            state.slots[slot].surface.pixels(size)
        }
    }

    impl Targets for Pool {
        fn description(&self) -> TargetDescription {
            self.inner.state.lock().expect("pool state").description
        }

        fn acquire(&self) -> Option<AcquiredTarget> {
            let mut state = self.inner.state.lock().expect("pool state");
            let slot = state.slots.iter().position(|slot| !slot.borrowed)?;
            state.slots[slot].borrowed = true;
            let generation = state.slots[slot].generation;
            let size = state.description.size;
            let surface = Surface(state.slots[slot].surface.0.clone());
            drop(state);
            Some(AcquiredTarget::new(
                generation,
                slot,
                size,
                Box::new(Lease {
                    inner: self.inner.clone(),
                    slot,
                    generation,
                    surface,
                }),
            ))
        }
    }

    struct Lease {
        inner: Arc<PoolInner>,
        slot: usize,
        generation: u64,
        surface: Surface,
    }

    impl Lease {
        fn finish(&self) {
            let mut state = self.inner.state.lock().expect("pool state");
            if state
                .slots
                .get(self.slot)
                .is_some_and(|slot| slot.generation == self.generation)
            {
                state.slots[self.slot].borrowed = false;
            }
        }
    }

    impl TargetLease for Lease {
        fn handle(&mut self) -> TargetHandle<'_> {
            TargetHandle::IoSurface(self.surface.ptr())
        }

        fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
            self.inner
                .submissions
                .lock()
                .expect("submissions")
                .push(completion);
            self.finish();
            Ok(())
        }

        fn release(self: Box<Self>) {
            self.finish();
        }
    }

    fn assert_triangle(pixels: &[u8], size: PhysicalSize) {
        assert_eq!(
            pixels.len(),
            size.width as usize * size.height as usize * 4,
            "tightly packed RGBA8"
        );
        let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
        let centre =
            ((size.height as usize / 2) * size.width as usize + size.width as usize / 2) * 4;
        assert_ne!(
            pixels[centre..centre + 4],
            background,
            "the triangle is drawn over the clear colour"
        );
        let painted = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| **pixel != background)
            .count();
        assert!(
            painted > (size.width as usize * size.height as usize) / 20,
            "the triangle covers a visible share of the frame ({painted} px)"
        );
    }

    #[test]
    fn host_targets_render_into_iosurfaces_and_survive_a_resize() {
        if !vulkan_available() {
            println!("skipped: no Vulkan loader");
            return;
        }

        let first = PhysicalSize::new(96, 64);
        let pool = Arc::new(Pool::new(first, 2));
        let targets: Arc<dyn Targets> = pool.clone();
        let mut renderer = VulkanRenderer::new_for_targets(FrameFormat::Bgra8, None)
            .expect("a device for host-owned BGRA targets");

        let mut target = targets.acquire().expect("a slot in generation 1");
        assert_eq!(target.pool_generation(), 1);
        assert_eq!(target.size(), first);
        let slot = target.slot_index();
        let completion = renderer
            .render_host_target(&mut target, std::f32::consts::FRAC_PI_6)
            .expect("one host frame");
        assert_eq!(completion.source_generation, 1);
        assert!(
            matches!(&completion.sync, TargetSync::Ready),
            "an IOSurface target is ready before submit returns"
        );
        target.submit(completion).expect("submitted");
        assert_triangle(&pool.pixels(slot, first), first);

        let second = PhysicalSize::new(128, 96);
        pool.resize(second);
        assert_eq!(targets.description().pool_generation, 2);
        assert_eq!(targets.description().size, second);

        let mut target = targets.acquire().expect("a slot in generation 2");
        assert_eq!(target.pool_generation(), 2);
        assert_eq!(target.size(), second);
        let slot = target.slot_index();
        let completion = renderer
            .render_host_target(&mut target, std::f32::consts::FRAC_PI_3)
            .expect("one resized host frame");
        assert_eq!(completion.source_generation, 1);
        target.submit(completion).expect("submitted");
        assert_triangle(&pool.pixels(slot, second), second);
    }
}

/// Stage 2 on Linux: a `/dev/udmabuf`-backed `Targets` pool hands real
/// DMA-BUF descriptors to the Vulkan renderer, which imports each slot into
/// a Vulkan image, draws the triangle and submits the lease back with a
/// ready or explicit-sync-fd completion.
#[cfg(target_os = "linux")]
mod stage2_linux {
    use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
    use std::sync::{Arc, Mutex};

    use nsh_render::{
        AcquiredTarget, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
        TargetCompletion, TargetDescription, TargetDmaBufPlane, TargetHandle, TargetLease,
        TargetSync, Targets,
    };
    use nsh_vulkan_source_native::renderer::{VulkanRenderer, vulkan_available};

    const UDMABUF_CREATE: libc::Ioctl = 0x4018_7542 as libc::Ioctl;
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
        if size > 0 { size as usize } else { 4096 }
    }

    fn udmabuf_fd(size: PhysicalSize) -> Option<OwnedFd> {
        let stride = size.width * 4;
        let tight = stride as usize * size.height as usize;
        let page = page_size();
        let len = tight.checked_add(page - 1)? / page * page;
        // SAFETY: a static NUL-terminated path; open returns a new fd or -1.
        let udmabuf =
            unsafe { libc::open(c"/dev/udmabuf".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if udmabuf < 0 {
            return None;
        }
        // SAFETY: `udmabuf` is a fresh descriptor owned here.
        let udmabuf = unsafe { OwnedFd::from_raw_fd(udmabuf) };
        // SAFETY: static NUL-terminated name and valid memfd flags.
        let memfd = unsafe {
            libc::memfd_create(
                c"nsh-vulkan-stage2-test".as_ptr(),
                libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
            )
        };
        if memfd < 0 {
            return None;
        }
        // SAFETY: `memfd` is a fresh descriptor owned here.
        let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
        // SAFETY: `memfd` is live; ftruncate sizes the backing file.
        if unsafe { libc::ftruncate(memfd.as_raw_fd(), len as libc::off_t) } != 0 {
            return None;
        }
        // SAFETY: `memfd` is live; sealing shrink pins the size for udmabuf.
        if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
            return None;
        }
        let create = UdmabufCreate {
            memfd: memfd.as_raw_fd() as u32,
            flags: UDMABUF_FLAGS_CLOEXEC,
            offset: 0,
            size: len as u64,
        };
        // SAFETY: `udmabuf` is open and `create` is a valid UDMABUF_CREATE.
        let dmabuf = unsafe { libc::ioctl(udmabuf.as_raw_fd(), UDMABUF_CREATE, &create) };
        if dmabuf < 0 {
            return None;
        }
        // SAFETY: the ioctl returned a new owned descriptor.
        Some(unsafe { OwnedFd::from_raw_fd(dmabuf) })
    }

    struct Slot {
        fd: OwnedFd,
        stride: u32,
        borrowed: bool,
    }

    struct PoolState {
        description: TargetDescription,
        slots: Vec<Slot>,
    }

    struct PoolInner {
        state: Mutex<PoolState>,
        submissions: Mutex<Vec<(u64, bool)>>,
    }

    struct Pool {
        inner: Arc<PoolInner>,
    }

    impl Pool {
        fn new(size: PhysicalSize, slot_count: usize) -> Option<Self> {
            let description = TargetDescription::new(
                1,
                size,
                FrameFormat::Rgba8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                1,
                slot_count,
            );
            let slots = Self::slots(size, slot_count)?;
            Some(Self {
                inner: Arc::new(PoolInner {
                    state: Mutex::new(PoolState { description, slots }),
                    submissions: Mutex::new(Vec::new()),
                }),
            })
        }

        fn slots(size: PhysicalSize, count: usize) -> Option<Vec<Slot>> {
            let stride = size.width.checked_mul(4)?;
            (0..count)
                .map(|_| {
                    Some(Slot {
                        fd: udmabuf_fd(size)?,
                        stride,
                        borrowed: false,
                    })
                })
                .collect()
        }

        fn resize(&self, size: PhysicalSize) -> bool {
            let mut state = self.inner.state.lock().expect("pool state");
            let generation = state.description.pool_generation + 1;
            let Some(slots) = Self::slots(size, state.description.slot_count) else {
                return false;
            };
            state.description.pool_generation = generation;
            state.description.size = size;
            state.slots = slots;
            true
        }

        fn slot_fd(&self, generation: u64, slot: usize) -> Option<(OwnedFd, u32)> {
            let state = self.inner.state.lock().expect("pool state");
            if state.description.pool_generation != generation {
                return None;
            }
            let slot = state.slots.get(slot)?;
            Some((slot.fd.try_clone().ok()?, slot.stride))
        }
    }

    impl Targets for Pool {
        fn description(&self) -> TargetDescription {
            self.inner.state.lock().expect("pool state").description
        }

        fn acquire(&self) -> Option<AcquiredTarget> {
            let mut state = self.inner.state.lock().expect("pool state");
            let slot = state.slots.iter().position(|slot| !slot.borrowed)?;
            let fd = state.slots[slot].fd.try_clone().ok()?;
            state.slots[slot].borrowed = true;
            let generation = state.description.pool_generation;
            let size = state.description.size;
            let stride = state.slots[slot].stride;
            drop(state);
            Some(AcquiredTarget::new(
                generation,
                slot,
                size,
                Box::new(Lease {
                    inner: self.inner.clone(),
                    slot,
                    generation,
                    size,
                    stride,
                    fd,
                }),
            ))
        }
    }

    struct Lease {
        inner: Arc<PoolInner>,
        slot: usize,
        generation: u64,
        size: PhysicalSize,
        stride: u32,
        fd: OwnedFd,
    }

    impl Lease {
        fn finish(&self) {
            let mut state = self.inner.state.lock().expect("pool state");
            if state.description.pool_generation == self.generation
                && let Some(slot) = state.slots.get_mut(self.slot)
            {
                slot.borrowed = false;
            }
        }
    }

    impl TargetLease for Lease {
        fn handle(&mut self) -> TargetHandle<'_> {
            let mut planes = [None; 4];
            planes[0] = Some(TargetDmaBufPlane {
                fd: self.fd.as_fd(),
                offset: 0,
                stride: self.stride,
            });
            TargetHandle::DmaBuf {
                planes,
                plane_count: 1,
                modifier: 0,
            }
        }

        fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
            let sync_fd = matches!(&completion.sync, TargetSync::SyncFd(_));
            let _ = self.size;
            self.inner
                .submissions
                .lock()
                .expect("submissions")
                .push((completion.source_generation, sync_fd));
            self.finish();
            Ok(())
        }

        fn release(self: Box<Self>) {
            self.finish();
        }
    }

    fn mapped_slot_pixels(fd: &OwnedFd, size: PhysicalSize, stride: u32) -> Option<Vec<u8>> {
        let width = size.width as usize;
        let height = size.height as usize;
        let stride = stride as usize;
        let length = stride * height;
        // SAFETY: `fd` is a live udmabuf descriptor covering `length` bytes.
        let mapped = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_READ,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return None;
        }
        super::dmabuf_sync(
            fd.as_raw_fd(),
            super::DMA_BUF_SYNC_START | super::DMA_BUF_SYNC_READ,
        );
        // SAFETY: `mmap` returned a readable mapping of `length` bytes.
        let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), length) };
        let mut pixels = vec![0_u8; width * height * 4];
        for y in 0..height {
            pixels[y * width * 4..(y + 1) * width * 4]
                .copy_from_slice(&bytes[y * stride..y * stride + width * 4]);
        }
        super::dmabuf_sync(
            fd.as_raw_fd(),
            super::DMA_BUF_SYNC_END | super::DMA_BUF_SYNC_READ,
        );
        // SAFETY: unmaps the mapping created above.
        assert_eq!(unsafe { libc::munmap(mapped, length) }, 0);
        Some(pixels)
    }

    fn assert_triangle(pixels: &[u8], size: PhysicalSize) {
        assert_eq!(pixels.len(), size.width as usize * size.height as usize * 4);
        let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
        let centre =
            ((size.height as usize / 2) * size.width as usize + size.width as usize / 2) * 4;
        assert_ne!(
            pixels[centre..centre + 4],
            background,
            "the triangle is drawn over the clear colour"
        );
        let painted = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| **pixel != background)
            .count();
        assert!(
            painted > (size.width as usize * size.height as usize) / 20,
            "the triangle covers a visible share of the frame ({painted} px)"
        );
    }

    #[test]
    fn host_targets_import_dmabuf_slots_and_render_pixels() {
        if !vulkan_available() {
            println!("skipped: no Vulkan loader");
            return;
        }
        let first = PhysicalSize::new(64, 64);
        let Some(pool) = Pool::new(first, 2) else {
            println!("skipped: /dev/udmabuf is unavailable");
            return;
        };
        let pool = Arc::new(pool);
        let targets: Arc<dyn Targets> = pool.clone();
        let mut renderer = match VulkanRenderer::new_for_targets(FrameFormat::Rgba8, None) {
            Ok(renderer) => renderer,
            Err(error) => {
                println!("skipped: no DMA-BUF-capable Vulkan host target device ({error})");
                return;
            }
        };

        let mut first_slot = None;
        let mut first_had_sync_fd = false;
        for frame_index in 0..3 {
            let mut target = targets.acquire().expect("a slot in generation 1");
            let slot = target.slot_index();
            let generation = target.pool_generation();
            assert_eq!(generation, 1);
            let angle = std::f32::consts::FRAC_PI_6 + frame_index as f32 * 0.2;
            let completion = match renderer.render_host_target(&mut target, angle) {
                Ok(completion) => completion,
                Err(error) => {
                    if frame_index == 0 {
                        println!(
                            "skipped: the Vulkan driver rejected the /dev/udmabuf host target \
                             ({error})"
                        );
                        return;
                    }
                    panic!("follow-up host target frame failed: {error}");
                }
            };
            assert_eq!(completion.source_generation, 1);
            assert!(
                matches!(&completion.sync, TargetSync::Ready | TargetSync::SyncFd(_)),
                "a Linux host target reports ready or an explicit sync fd"
            );
            let had_sync_fd = matches!(&completion.sync, TargetSync::SyncFd(_));
            if let TargetSync::SyncFd(fd) = &completion.sync {
                assert!(
                    super::poll_sync_fd(fd.as_raw_fd(), 5_000).expect("poll the sync fd"),
                    "the host target sync fd timed out"
                );
            }
            target.submit(completion).expect("submitted");
            if frame_index == 0 {
                first_slot = Some(slot);
                first_had_sync_fd = had_sync_fd;
            }
        }
        {
            let submissions = pool.inner.submissions.lock().expect("submissions");
            assert!(
                submissions.len() >= 3,
                "three generation-1 frames were submitted: {submissions:?}"
            );
            assert_eq!(submissions[0].0, 1);
            assert_eq!(submissions[0].1, first_had_sync_fd);
            for &(source_generation, _) in &submissions[..3] {
                assert_eq!(source_generation, 1);
            }
        }
        let generation = 1;
        let slot = first_slot.expect("the first frame's slot");
        let (fd, stride) = pool.slot_fd(generation, slot).expect("the slot fd");
        let Some(pixels) = mapped_slot_pixels(&fd, first, stride) else {
            println!("skipped: the udmabuf target is not CPU-mappable");
            return;
        };
        assert_triangle(&pixels, first);

        let second = PhysicalSize::new(64, 80);
        assert!(pool.resize(second), "the pool resizes");
        assert_eq!(targets.description().pool_generation, 2);
        assert_eq!(targets.description().size, second);
        let mut target = targets.acquire().expect("a slot in generation 2");
        let slot = target.slot_index();
        let generation = target.pool_generation();
        assert_eq!(generation, 2);
        let completion = renderer
            .render_host_target(&mut target, std::f32::consts::FRAC_PI_3)
            .expect("one resized host frame");
        assert_eq!(completion.source_generation, 1);
        if let TargetSync::SyncFd(fd) = &completion.sync {
            assert!(
                super::poll_sync_fd(fd.as_raw_fd(), 5_000).expect("poll the resized sync fd"),
                "the resized host target sync fd timed out"
            );
        }
        target.submit(completion).expect("submitted");
        let (fd, stride) = pool.slot_fd(generation, slot).expect("the new slot fd");
        let Some(pixels) = mapped_slot_pixels(&fd, second, stride) else {
            println!("skipped: the resized udmabuf target is not CPU-mappable");
            return;
        };
        assert_triangle(&pixels, second);
    }
}

/// Stage 2 on Windows: a real D3D11 shared-texture + shared-fence `Targets`
/// pool, built exactly as `WindowsGenerationPool` builds it. A renderer
/// pinned to the pool's adapter imports the NT handles into Vulkan, draws,
/// signals the produced fence and the D3D11 side waits for that signal,
/// copies the texture to staging and checks the pixels. A second generation
/// exercises the resize/import-rebuild path.
#[cfg(target_os = "windows")]
mod stage2_windows {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use nsh_render::{
        AcquiredTarget, AdapterLuid, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
        TargetCompletion, TargetDescription, TargetHandle, TargetLease, TargetSync, Targets,
    };
    use nsh_vulkan_source_native::renderer::{VulkanRenderer, vulkan_available};
    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_FENCE_FLAG_SHARED, D3D11_MAP_READ,
        D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
        D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11Fence,
        ID3D11Resource, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1,
    };
    use windows::core::{Interface, PCWSTR};

    /// The NT-handle access rights the host exports its textures with.
    const TEXTURE_ACCESS: u32 = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;

    struct Generation {
        generation: u64,
        size: PhysicalSize,
        textures: Vec<ID3D11Texture2D>,
        handles: Vec<HANDLE>,
        borrowed: Vec<bool>,
        next_value: u64,
        produced: ID3D11Fence,
        produced_handle: HANDLE,
        /// Kept alive so the exported `consumed_handle` stays valid.
        _consumed: ID3D11Fence,
        consumed_handle: HANDLE,
    }

    struct PoolInner {
        device: ID3D11Device,
        device5: ID3D11Device5,
        context: ID3D11DeviceContext,
        generation: Mutex<Generation>,
        description: Mutex<TargetDescription>,
        submissions: Mutex<Vec<TargetCompletion>>,
        /// Handles of replaced generations, kept open until the pool drops so
        /// a late Vulkan resource teardown never races a closed handle.
        retired: Mutex<Vec<HANDLE>>,
    }

    // SAFETY: the pool carries only process-wide NT handles, free-threaded
    // D3D11 interfaces and synchronised state.
    unsafe impl Send for PoolInner {}
    // SAFETY: as above; shared access reads handles and locked state.
    unsafe impl Sync for PoolInner {}

    impl Drop for PoolInner {
        fn drop(&mut self) {
            // SAFETY: the pool owns every handle and closes each once.
            unsafe {
                for handle in self.retired.lock().expect("retired").drain(..) {
                    let _ = CloseHandle(handle);
                }
                let generation = self.generation.lock().expect("generation");
                for handle in &generation.handles {
                    let _ = CloseHandle(*handle);
                }
                let _ = CloseHandle(generation.produced_handle);
                let _ = CloseHandle(generation.consumed_handle);
            }
        }
    }

    struct Pool {
        inner: Arc<PoolInner>,
        adapter_luid: AdapterLuid,
    }

    impl Pool {
        fn new(
            device: ID3D11Device,
            context: ID3D11DeviceContext,
            size: PhysicalSize,
            slot_count: usize,
        ) -> Option<Self> {
            let device5: ID3D11Device5 = device.cast().ok()?;
            let adapter_luid = adapter_luid(&device)?;
            let generation = build_generation(&device5, 1, size, slot_count)?;
            Some(Self {
                inner: Arc::new(PoolInner {
                    device,
                    device5,
                    context,
                    generation: Mutex::new(generation),
                    description: Mutex::new(TargetDescription::new(
                        1,
                        size,
                        FrameFormat::Rgba8,
                        ColorSpace::Srgb,
                        AlphaMode::Opaque,
                        1,
                        slot_count,
                    )),
                    submissions: Mutex::new(Vec::new()),
                    retired: Mutex::new(Vec::new()),
                }),
                adapter_luid,
            })
        }

        fn resize(&self, size: PhysicalSize) {
            let count = self
                .inner
                .description
                .lock()
                .expect("description")
                .slot_count;
            let next_generation = self.inner.generation.lock().expect("generation").generation + 1;
            let Some(fresh) = build_generation(&self.inner.device5, next_generation, size, count)
            else {
                return;
            };
            let mut retired = self.inner.retired.lock().expect("retired");
            {
                let mut generation = self.inner.generation.lock().expect("generation");
                retired.extend(generation.handles.iter().copied());
                retired.push(generation.produced_handle);
                retired.push(generation.consumed_handle);
                *generation = fresh;
            }
            drop(retired);
            let mut description = self.inner.description.lock().expect("description");
            description.pool_generation = next_generation;
            description.size = size;
        }

        /// The `produced` fence of `generation`.
        fn produced_of(&self, generation: u64) -> Option<ID3D11Fence> {
            let current = self.inner.generation.lock().expect("generation");
            (current.generation == generation).then(|| current.produced.clone())
        }

        /// The pixels of `slot` in `generation`, copied to a staging texture.
        fn pixels(&self, generation: u64, slot: usize, size: PhysicalSize) -> Vec<u8> {
            let current = self.inner.generation.lock().expect("generation");
            assert_eq!(current.generation, generation);
            read_texture(
                &self.inner.device,
                &self.inner.context,
                &current.textures[slot],
                size,
            )
        }
    }

    impl Targets for Pool {
        fn description(&self) -> TargetDescription {
            *self.inner.description.lock().expect("description")
        }

        fn acquire(&self) -> Option<AcquiredTarget> {
            let mut generation = self.inner.generation.lock().expect("generation");
            let slot = generation.borrowed.iter().position(|borrowed| !borrowed)?;
            generation.borrowed[slot] = true;
            let number = generation.generation;
            let size = generation.size;
            let texture_handle = generation.handles[slot];
            let produced_handle = generation.produced_handle;
            let consumed_handle = generation.consumed_handle;
            let value = generation.next_value;
            generation.next_value += 1;
            drop(generation);
            Some(AcquiredTarget::new(
                number,
                slot,
                size,
                Box::new(Lease {
                    inner: self.inner.clone(),
                    slot,
                    generation: number,
                    value,
                    texture_handle,
                    produced_handle,
                    consumed_handle,
                }),
            ))
        }

        fn adapter_luid(&self) -> Option<AdapterLuid> {
            Some(self.adapter_luid)
        }
    }

    struct Lease {
        inner: Arc<PoolInner>,
        slot: usize,
        generation: u64,
        value: u64,
        texture_handle: HANDLE,
        produced_handle: HANDLE,
        consumed_handle: HANDLE,
    }

    // SAFETY: the lease carries process-wide NT handles and shared state;
    // nothing in it is thread-affine. `TargetLease` requires `Send`.
    unsafe impl Send for Lease {}

    impl Lease {
        fn finish(&self) {
            let mut generation = self.inner.generation.lock().expect("generation");
            if generation.generation == self.generation {
                generation.borrowed[self.slot] = false;
            }
        }
    }

    impl TargetLease for Lease {
        fn handle(&mut self) -> TargetHandle<'_> {
            TargetHandle::SharedD3d12 {
                texture_handle: self.texture_handle.0,
                produced_fence: self.produced_handle.0,
                consumed_fence: self.consumed_handle.0,
                next_fence_value: self.value,
            }
        }

        fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
            self.inner
                .submissions
                .lock()
                .expect("submissions")
                .push(completion);
            self.finish();
            Ok(())
        }

        fn release(self: Box<Self>) {
            self.finish();
        }
    }

    fn build_generation(
        device5: &ID3D11Device5,
        generation: u64,
        size: PhysicalSize,
        slot_count: usize,
    ) -> Option<Generation> {
        let device: ID3D11Device = device5.cast().ok()?;
        let mut textures = Vec::with_capacity(slot_count);
        let mut handles = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.width.max(1),
                Height: size.height.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED).0
                    as u32,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: a valid descriptor and an out pointer.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
            let texture = texture?;
            let resource: IDXGIResource1 = texture.cast().ok()?;
            // SAFETY: a live shared texture; read/write access, no name.
            let handle =
                unsafe { resource.CreateSharedHandle(None, TEXTURE_ACCESS, PCWSTR::null()) }
                    .ok()?;
            textures.push(texture);
            handles.push(handle);
        }
        let (produced, produced_handle) = create_fence(device5)?;
        let (consumed, consumed_handle) = create_fence(device5)?;
        Some(Generation {
            generation,
            size,
            textures,
            handles,
            borrowed: vec![false; slot_count],
            next_value: 1,
            produced,
            produced_handle,
            _consumed: consumed,
            consumed_handle,
        })
    }

    fn create_fence(device5: &ID3D11Device5) -> Option<(ID3D11Fence, HANDLE)> {
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: a plain shared-fence creation on the live device.
        unsafe { device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence) }.ok()?;
        let fence = fence?;
        // SAFETY: a live shared fence; every right and no name.
        let handle =
            unsafe { fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;
        Some((fence, handle))
    }

    fn create_device(driver: D3D_DRIVER_TYPE) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: a plain device creation with valid out pointers.
        let created = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        created.ok()?;
        Some((device?, context?))
    }

    fn adapter_luid(device: &ID3D11Device) -> Option<AdapterLuid> {
        let dxgi: IDXGIDevice = device.cast().ok()?;
        // SAFETY: COM calls on the live DXGI device and adapter.
        let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
        let desc = unsafe { adapter.GetDesc() }.ok()?;
        Some(AdapterLuid::new(
            desc.AdapterLuid.HighPart as u32,
            desc.AdapterLuid.LowPart,
        ))
    }

    /// Polls the D3D11 side of the shared fence until the Vulkan signal
    /// crosses, or reports the timeout.
    fn wait_for_produced(fence: &ID3D11Fence, value: u64) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // SAFETY: a completed-value query on the live shared fence.
            if unsafe { fence.GetCompletedValue() } >= value {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn read_texture(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        texture: &ID3D11Texture2D,
        size: PhysicalSize,
    ) -> Vec<u8> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.width.max(1),
            Height: size.height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8B8A8_UNORM,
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
        // SAFETY: a valid staging descriptor and an out pointer.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
            .expect("a staging texture");
        let staging = staging.expect("a staging texture");
        let destination: ID3D11Resource = staging.cast().expect("a D3D11 resource");
        let source: ID3D11Resource = texture.cast().expect("a D3D11 resource");
        // SAFETY: both textures live on this device and match in shape.
        unsafe { context.CopyResource(&destination, &source) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: a read mapping of the live staging texture.
        unsafe { context.Map(&destination, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
            .expect("a read mapping");
        let width = size.width as usize;
        let height = size.height as usize;
        let row = mapped.RowPitch as usize;
        let mut pixels = vec![0_u8; width * height * 4];
        let base = mapped.pData.cast::<u8>();
        // SAFETY: the mapping covers `RowPitch * height` readable bytes.
        unsafe {
            for y in 0..height {
                std::ptr::copy_nonoverlapping(
                    base.add(y * row),
                    pixels.as_mut_ptr().add(y * width * 4),
                    width * 4,
                );
            }
            context.Unmap(&destination, 0);
        }
        pixels
    }

    fn assert_triangle(pixels: &[u8], size: PhysicalSize) {
        assert_eq!(
            pixels.len(),
            size.width as usize * size.height as usize * 4,
            "tightly packed RGBA8"
        );
        let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
        let centre =
            ((size.height as usize / 2) * size.width as usize + size.width as usize / 2) * 4;
        assert_ne!(
            pixels[centre..centre + 4],
            background,
            "the triangle crossed Vulkan -> D3D11"
        );
        let painted = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| **pixel != background)
            .count();
        assert!(
            painted > (size.width as usize * size.height as usize) / 20,
            "the triangle covers a visible share of the frame ({painted} px)"
        );
    }

    fn build_rig(size: PhysicalSize) -> Option<(Arc<Pool>, VulkanRenderer)> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let Some((device, context)) = create_device(driver) else {
                continue;
            };
            let Some(pool) = Pool::new(device, context, size, 2) else {
                continue;
            };
            let pool = Arc::new(pool);
            match VulkanRenderer::new_for_targets(FrameFormat::Rgba8, Some(pool.adapter_luid)) {
                Ok(renderer) => return Some((pool, renderer)),
                Err(error) => {
                    println!("skipping adapter {:?}: {error}", pool.adapter_luid);
                }
            }
        }
        None
    }

    #[test]
    fn host_targets_render_through_shared_textures_and_resize() {
        if !vulkan_available() {
            println!("skipped: no Vulkan loader");
            return;
        }
        let first = PhysicalSize::new(96, 64);
        let Some((pool, mut renderer)) = build_rig(first) else {
            println!("skipped: no D3D11 adapter that a Vulkan device can also use");
            return;
        };
        let targets: Arc<dyn Targets> = pool.clone();

        let mut target = targets.acquire().expect("a slot in generation 1");
        let slot = target.slot_index();
        let generation = target.pool_generation();
        assert_eq!(generation, 1);
        let completion = renderer
            .render_host_target(&mut target, std::f32::consts::FRAC_PI_6)
            .expect("one host frame");
        assert_eq!(completion.source_generation, 1);
        let TargetSync::FenceValue(value) = &completion.sync else {
            panic!("a Windows host target reports the produced fence value");
        };
        let value = *value;
        target.submit(completion).expect("submitted");

        let produced = pool
            .produced_of(generation)
            .expect("the generation's fence");
        assert!(
            wait_for_produced(&produced, value),
            "the D3D11 side observes the Vulkan signal at {value}"
        );
        assert_triangle(&pool.pixels(generation, slot, first), first);

        let second = PhysicalSize::new(128, 96);
        pool.resize(second);
        assert_eq!(targets.description().pool_generation, 2);
        assert_eq!(targets.description().size, second);

        let mut target = targets.acquire().expect("a slot in generation 2");
        let slot = target.slot_index();
        let generation = target.pool_generation();
        assert_eq!(generation, 2);
        let completion = renderer
            .render_host_target(&mut target, std::f32::consts::FRAC_PI_3)
            .expect("one resized host frame");
        let TargetSync::FenceValue(value) = &completion.sync else {
            panic!("a Windows host target reports the produced fence value");
        };
        let value = *value;
        target.submit(completion).expect("submitted");

        let produced = pool.produced_of(generation).expect("the new fence");
        assert!(
            wait_for_produced(&produced, value),
            "the resized generation's signal crosses to D3D11"
        );
        assert_triangle(&pool.pixels(generation, slot, second), second);

        // The renderer's imports and semaphore must die before the pool
        // closes the NT handles they alias.
        drop(renderer);
        drop(targets);
    }
}

/// Copies a DMA-BUF frame's pixels back through the exported descriptor,
/// mapping its single linear plane. `None` when the memory is not
/// CPU-mappable (a `DEVICE_LOCAL` allocation on some drivers).
#[cfg(target_os = "linux")]
fn dmabuf_pixels(frame: &nsh_render::Frame) -> Option<Vec<u8>> {
    use std::os::fd::AsRawFd;

    let nsh_render::Frame::DmaBuf(frame) = frame else {
        panic!("expected a DMA-BUF frame");
    };
    assert!(matches!(
        frame.format(),
        nsh_render::FrameFormat::Rgba8 | nsh_render::FrameFormat::Bgra8
    ));
    if let Some(sync_fd) = frame.sync_fd() {
        assert!(
            poll_sync_fd(sync_fd.as_raw_fd(), 5_000).expect("poll the frame's sync fd"),
            "the frame's explicit sync fd timed out"
        );
    }
    let plane = &frame.planes()[0];
    let size = frame.size();
    let width = size.width as usize;
    let height = size.height as usize;
    let stride = plane.stride() as usize;
    let offset = plane.offset() as usize;
    let length = offset + stride * (height - 1) + width * 4;
    // SAFETY: the frame owns its descriptor for the duration of this call
    // and the linear plane covers `length` bytes.
    let mapped = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            length,
            libc::PROT_READ,
            libc::MAP_SHARED,
            plane.fd().as_raw_fd(),
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        let error = std::io::Error::last_os_error();
        if matches!(
            error.raw_os_error(),
            Some(libc::EINVAL | libc::EACCES | libc::ENODEV)
        ) {
            return None;
        }
        panic!("mapping the DMA-BUF plane: {error}");
    }
    dmabuf_sync(
        plane.fd().as_raw_fd(),
        DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
    );
    // SAFETY: `mmap` returned a readable mapping of `length` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), length) };
    let mut pixels = vec![0_u8; width * height * 4];
    for y in 0..height {
        let start = offset + y * stride;
        pixels[y * width * 4..(y + 1) * width * 4]
            .copy_from_slice(&bytes[start..start + width * 4]);
    }
    dmabuf_sync(plane.fd().as_raw_fd(), DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ);
    // SAFETY: unmaps the mapping created above with the same pointer/length.
    assert_eq!(unsafe { libc::munmap(mapped, length) }, 0);
    Some(pixels)
}

#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_START: u64 = 0 << 2;
#[cfg(target_os = "linux")]
const DMA_BUF_SYNC_END: u64 = 1 << 2;
/// `DMA_BUF_IOCTL_SYNC` (`_IOW('b', 0, struct dma_buf_sync)`).
#[cfg(target_os = "linux")]
const DMA_BUF_IOCTL_SYNC: libc::Ioctl = 0x4008_6200 as libc::Ioctl;

#[cfg(target_os = "linux")]
#[repr(C)]
struct DmaBufSync {
    flags: u64,
}

#[cfg(target_os = "linux")]
fn dmabuf_sync(fd: std::os::fd::RawFd, flags: u64) {
    let sync = DmaBufSync { flags };
    loop {
        // SAFETY: `fd` is a live DMA-BUF descriptor and `sync` is a fully
        // initialised request for DMA_BUF_IOCTL_SYNC.
        let result = unsafe { libc::ioctl(fd, DMA_BUF_IOCTL_SYNC, &sync) };
        if result == 0 {
            return;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        eprintln!("DMA_BUF_IOCTL_SYNC failed: {error}");
        return;
    }
}

/// Polls `sync_fd` for readability (`POLLIN`), retrying on `EINTR` against
/// one deadline. Returns `Ok(true)` when signalled and `Ok(false)` on
/// timeout.
#[cfg(target_os = "linux")]
fn poll_sync_fd(fd: std::os::fd::RawFd, timeout_ms: i32) -> std::io::Result<bool> {
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(u64::try_from(timeout_ms.max(0)).unwrap_or(0));
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let now = std::time::Instant::now();
        let remaining = if now >= deadline {
            0
        } else {
            i32::try_from(deadline.saturating_duration_since(now).as_millis().max(1))
                .unwrap_or(i32::MAX)
        };
        pollfd.revents = 0;
        // SAFETY: `pollfd` is a valid one-element poll array.
        let result = unsafe { libc::poll(&mut pollfd, 1, remaining) };
        if result > 0 {
            if pollfd.revents & libc::POLLNVAL != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EBADF));
            }
            if pollfd.revents & libc::POLLERR != 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EIO));
            }
            if pollfd.revents & libc::POLLIN != 0 {
                return Ok(true);
            }
            if remaining == 0 {
                return Ok(false);
            }
            continue;
        }
        if result == 0 {
            return Ok(false);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            if std::time::Instant::now() >= deadline {
                return Ok(false);
            }
            continue;
        }
        return Err(error);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_dmabuf_frame_is_exported_linear_and_holds_the_triangle() {
    if !vulkan_available() {
        println!("skipped: no Vulkan loader");
        return;
    }
    let size = PhysicalSize::new(96, 64);
    let mut renderer = match VulkanRenderer::new_dmabuf(size) {
        Ok(renderer) => renderer,
        Err(error) => {
            println!("skipped: no exportable DMA-BUF Vulkan device ({error})");
            return;
        }
    };
    assert_eq!(renderer.size(), size);
    let frame_count = nsh_render::TARGET_SLOTS + 1;
    let mut checked_wrapped = false;
    for index in 0..frame_count {
        let handoff = renderer
            .render_dmabuf(std::f32::consts::FRAC_PI_6 + index as f32 * 0.2)
            .expect("a DMA-BUF frame")
            .expect("a free DMA-BUF slot");
        let (frame, release, presented) = handoff.into_hooks();
        let nsh_render::Frame::DmaBuf(dmabuf) = &frame else {
            panic!("the handoff carries a DMA-BUF frame");
        };
        assert_eq!(dmabuf.modifier(), 0, "the exported plane is DRM linear");
        assert!(matches!(
            dmabuf.format(),
            nsh_render::FrameFormat::Rgba8 | nsh_render::FrameFormat::Bgra8
        ));

        let pixels = if index == frame_count - 1 {
            checked_wrapped = true;
            match dmabuf_pixels(&frame) {
                Some(pixels) => Some(pixels),
                None => {
                    println!("skipped: exported DMA-BUF memory is not CPU-mappable");
                    presented();
                    release();
                    drop(frame);
                    return;
                }
            }
        } else {
            None
        };
        presented();
        release();
        drop(frame);

        if let Some(pixels) = pixels {
            assert_eq!(pixels.len(), 96 * 64 * 4, "tightly packed RGBA8");
            let background: [u8; 4] = pixels[..4].try_into().expect("one RGBA pixel");
            let centre = (32 * 96 + 48) * 4;
            assert_ne!(
                pixels[centre..centre + 4],
                background,
                "the triangle is drawn over the clear colour"
            );
            let painted = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| **pixel != background)
                .count();
            assert!(
                painted > (96 * 64) / 20,
                "the triangle covers a visible share of the wrapped frame ({painted} px)"
            );
        }
    }
    assert!(
        checked_wrapped,
        "the wrapped-around slot was rendered and checked"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_source_declares_dmabuf_frames() {
    use nsh_render::{FrameKinds, PresentMode, Renderer};

    let capabilities = nsh_vulkan_source_native::Vulkan::default().capabilities();
    assert!(
        capabilities.kinds.contains(FrameKinds::DMA_BUF),
        "the source offers DMA-BUF frames: {:?}",
        capabilities.kinds
    );
    assert!(
        !capabilities.kinds.contains(FrameKinds::READBACK),
        "the source refuses a CPU-readback fallback: {:?}",
        capabilities.kinds
    );
    assert_eq!(capabilities.preferred, PresentMode::DmaBuf);
}
