//! The host-owned target pool: IOSurface slots a source renders into.
//!
//! Stage 1 has the source own its presentation memory. This pool inverts the
//! flow for a source attached with
//! [`ViewBinding::targets`](nsh_render_core::ViewBinding::targets): the host
//! makes the IOSurfaces, hands one out on
//! [`Targets::acquire`](nsh_render_core::Targets::acquire), and the source
//! submits it back once its pixels are ready. The pool then routes the
//! surface through the host's [`FrameOutlet`] exactly like a stage 1 frame,
//! so the coalescing mailbox, the main-thread presenter, statistics and
//! captures need no second code path.
//!
//! # Slot lifecycle
//!
//! A slot is *borrowed* from the moment [`MacTargetPool::acquire`] hands it
//! out until the delivery that carries it is dropped: a submitted target is
//! still borrowed while it waits in the mailbox, and an unsubmitted one is
//! released the moment its [`AcquiredTarget`](nsh_render_core::AcquiredTarget)
//! drops. Independently, the slot the layer actually took is *on screen*
//! until a later frame confirms presentation — a delivery the mailbox
//! superseded never reaches the presenter, so it never changes that slot.
//! [`IOSurfaceIsInUse`](objc2_io_surface::IOSurfaceRef::is_in_use) is the
//! third guard, covering a surface the window server still reads after its
//! lease returned.
//!
//! A resize builds a fresh generation and swaps it in. The old generation's
//! slots stay alive through the leases, deliveries and the layer that still
//! reference them, so a target acquired before the resize keeps its own
//! bookkeeping and is released safely — never into the new generation.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, Frame, FrameFormat, FrameOutlet, MAX_TARGET_SLOTS,
    MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderError, SharedSurface, SourceCapabilities,
    TARGET_SLOTS, TargetCompletion, TargetDescription, TargetHandle, TargetHint, TargetLease,
    TargetSync, Targets,
};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_io_surface::{
    IOSurfaceLockOptions, IOSurfaceRef, kIOSurfaceBytesPerElement, kIOSurfaceBytesPerRow,
    kIOSurfaceColorSpace, kIOSurfaceHeight, kIOSurfacePixelFormat, kIOSurfaceWidth,
};

/// The `BGRA` IOSurface pixel format, memory order B, G, R, A.
const BGRA: i32 = 0x4247_5241;
/// The `RGBA` IOSurface pixel format, memory order R, G, B, A.
const RGBA: i32 = 0x5247_4241;
/// `kCVPixelFormatType_64RGBAHalf`: half-float RGBA for the HDR path.
const RGHA: i32 = 0x5247_6841;

/// The IOSurface and Core Animation layout of one granted target format.
#[derive(Clone, Copy)]
struct Layout {
    /// The four-character IOSurface pixel format.
    fourcc: i32,
    /// The bytes one texel occupies.
    bytes_per_element: u32,
    /// The Core Graphics color space the surface is tagged with.
    color_space: &'static str,
}

impl Layout {
    /// The layout `format` and `color_space` describe.
    fn new(format: FrameFormat, color_space: ColorSpace) -> Self {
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

/// An IOSurface owned by a target generation.
///
/// `CFRetained` is safe to share across threads for an IOSurface, but the
/// generated `IOSurfaceRef` type carries no `Send`/`Sync` marker; the
/// wrapper supplies them so a generation can live in an `Arc` reachable
/// from the source's thread, the mailbox and the main queue.
struct Surface(CFRetained<IOSurfaceRef>);

// SAFETY: an IOSurface is reference counted and `CFRetain`/`CFRelease` are
// thread-safe. Slots are checked out through atomics, so no two threads
// write the same surface without the pool's own borrowing rule.
unsafe impl Send for Surface {}
// SAFETY: the same reasoning: shared access only reads the retained pointer
// or uses IOSurface's thread-safe queries and lock.
unsafe impl Sync for Surface {}

impl Surface {
    /// Allocates one surface at `size` in `layout`.
    fn create(size: PhysicalSize, layout: Layout) -> Option<Self> {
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
    fn ptr(&self) -> NonNull<c_void> {
        NonNull::new(self.0.as_ref() as *const IOSurfaceRef as *mut c_void)
            .expect("a retained IOSurface is never null")
    }

    /// Whether the window server is still reading the surface.
    fn is_in_use(&self) -> bool {
        self.0.is_in_use()
    }

    /// Takes the CPU mapping lock, returning whether it succeeded.
    fn lock(&self) -> bool {
        // SAFETY: a null seed pointer is allowed; options 0 take the ordinary
        // read/write lock.
        (unsafe { self.0.lock(IOSurfaceLockOptions(0), std::ptr::null_mut()) }) == 0
    }

    /// Releases the CPU mapping lock.
    fn unlock(&self) {
        // SAFETY: matches the lock taken by `lock`.
        unsafe { self.0.unlock(IOSurfaceLockOptions(0), std::ptr::null_mut()) };
    }

    /// The base address of the mapped pixels.
    fn base_address(&self) -> *mut u8 {
        self.0.base_address().as_ptr().cast::<u8>()
    }

    /// The stride between row starts, in bytes.
    fn bytes_per_row(&self) -> u32 {
        self.0.bytes_per_row() as u32
    }

    /// The allocation's size, in bytes.
    fn alloc_size(&self) -> usize {
        self.0.alloc_size()
    }
}

/// One slot of a target generation.
struct Slot {
    /// The surface this slot hands out.
    surface: Surface,
    /// Checked out by an acquired target or queued for the main queue.
    borrowed: AtomicBool,
    /// The layer last took this slot and no later frame retired it.
    on_screen: AtomicBool,
}

/// One pool generation: the slots built for one extent.
///
/// A lease, a release hook or a present hook keeps the generation it came
/// from alive. A resize swaps the pool's current generation but never
/// mutates the old one, so an in-flight target's bookkeeping stays exact.
struct GenerationPool {
    /// The pool generation these slots belong to.
    generation: u64,
    /// The physical extent every slot was allocated at.
    size: PhysicalSize,
    /// The generation's slots.
    slots: Vec<Slot>,
}

impl GenerationPool {
    /// Builds `slot_count` surfaces at `size`, or `None` if any allocation
    /// fails.
    fn new(generation: u64, size: PhysicalSize, layout: Layout, slot_count: usize) -> Option<Self> {
        let slots = (0..slot_count)
            .map(|_| {
                Some(Slot {
                    surface: Surface::create(size, layout)?,
                    borrowed: AtomicBool::new(false),
                    on_screen: AtomicBool::new(false),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            generation,
            size,
            slots,
        })
    }

    /// Checks out a free slot, locking it in CPU mode.
    ///
    /// A slot is free when no lease holds it, the layer did not take it,
    /// and the window server is not reading it. A CPU lock failure returns
    /// the slot and yields `None`, so the source retries rather than writing
    /// into memory another process maps.
    fn acquire(&self, cpu: bool) -> Option<usize> {
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.on_screen.load(Ordering::Acquire) || slot.surface.is_in_use() {
                continue;
            }
            // Compare-and-swap rather than a plain store: two source
            // threads may race for the same slot.
            if slot
                .borrowed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            if cpu && !slot.surface.lock() {
                slot.borrowed.store(false, Ordering::Release);
                return None;
            }
            return Some(index);
        }
        None
    }

    /// Returns a slot to the pool: its lease is over.
    fn release(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.borrowed.store(false, Ordering::Release);
        }
    }

    /// Commits a slot as the one on screen, retiring the previous one.
    ///
    /// The new slot is marked first, so it is never momentarily unprotected
    /// while the old marker is cleared.
    fn commit(&self, index: usize) {
        if let Some(slot) = self.slots.get(index) {
            slot.on_screen.store(true, Ordering::Release);
        }
        for (other, slot) in self.slots.iter().enumerate() {
            if other != index {
                slot.on_screen.store(false, Ordering::Release);
            }
        }
    }
}

/// The state shared by the pool and every generation it hands out.
struct Inner {
    /// The host's presentation path; cloned so a submitted target takes the
    /// same serial, generation and ledger as a stage 1 frame.
    outlet: FrameOutlet,
    /// The host's liveness flag, shared with the presenter: a torn-down
    /// host hands out and accepts nothing.
    alive: Arc<AtomicBool>,
    /// Whether a lease maps the pixels for a CPU source.
    cpu: bool,
    /// The granted texel format.
    format: FrameFormat,
    /// The granted color space.
    color_space: ColorSpace,
    /// The granted alpha mode.
    alpha: AlphaMode,
    /// The granted pool depth.
    slot_count: usize,
    /// The allocation layout the format implies.
    layout: Layout,
    /// The current generation and extent, swapped together under one lock.
    state: Mutex<PoolState>,
    /// The generation number handed out with acquired targets and
    /// descriptions.
    pool_generation: AtomicU64,
}

/// The current generation and the extent it was built at.
struct PoolState {
    /// The current physical extent; empty while rendering is suspended.
    size: PhysicalSize,
    /// The slots a source may acquire, absent when the extent is empty or
    /// the allocation failed.
    current: Option<Arc<GenerationPool>>,
}

/// The macOS host-owned target pool.
///
/// One pool backs one attached view. It is cheap to clone (the clone shares
/// the same slots) so the host can keep one reference and put another in the
/// view binding and the view's resize path.
#[derive(Clone)]
pub(crate) struct MacTargetPool {
    inner: Arc<Inner>,
}

impl MacTargetPool {
    /// Builds the pool a source's hint asks for, granting the host's
    /// presentation format.
    ///
    /// The depth is the hint's, clamped to the contract's range. A
    /// zero-sized view starts with no slots and hands out none until the
    /// first non-empty [`Self::resize`].
    pub(crate) fn new(
        hint: TargetHint,
        capabilities: SourceCapabilities,
        size: PhysicalSize,
        outlet: FrameOutlet,
        alive: Arc<AtomicBool>,
    ) -> Self {
        let slot_count = if hint.slot_count == 0 {
            TARGET_SLOTS
        } else {
            hint.slot_count
        }
        .clamp(MIN_TARGET_SLOTS, MAX_TARGET_SLOTS);
        let layout = Layout::new(hint.format, hint.color_space);
        let current = if size.is_empty() {
            None
        } else {
            match GenerationPool::new(1, size, layout, slot_count) {
                Some(pool) => Some(Arc::new(pool)),
                None => {
                    log::warn!("the macOS target pool could not allocate its IOSurfaces");
                    None
                }
            }
        };
        Self {
            inner: Arc::new(Inner {
                outlet,
                alive,
                // Only a source that declares CPU readback needs the mapped
                // pixels; every zero-copy kind imports the IOSurface.
                cpu: capabilities.preferred == PresentMode::Readback,
                format: hint.format,
                color_space: hint.color_space,
                alpha: hint.alpha,
                slot_count,
                layout,
                state: Mutex::new(PoolState { size, current }),
                pool_generation: AtomicU64::new(1),
            }),
        }
    }

    /// Changes the physical extent, rebuilding the slots when it differs.
    ///
    /// A no-op for the same extent. An empty extent drops the active
    /// generation and bumps the generation number; a non-empty one builds a
    /// fresh generation at the new size. The old generation's surfaces stay
    /// alive through the leases, deliveries and layer that still hold them.
    pub(crate) fn resize(&self, size: PhysicalSize) {
        if !self.inner.alive.load(Ordering::Acquire) {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if size == state.size {
            return;
        }
        let generation = self.inner.pool_generation.fetch_add(1, Ordering::AcqRel) + 1;
        state.size = size;
        state.current = if size.is_empty() {
            None
        } else {
            match GenerationPool::new(generation, size, self.inner.layout, self.inner.slot_count) {
                Some(pool) => Some(Arc::new(pool)),
                None => {
                    log::warn!("the macOS target pool could not rebuild its IOSurfaces");
                    None
                }
            }
        };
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
        // Drop the pool's own hold on the slots. In-flight leases and
        // queued deliveries keep theirs until they finish naturally.
        state.current = None;
    }
}

impl Targets for MacTargetPool {
    fn description(&self) -> TargetDescription {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        TargetDescription::new(
            self.inner.pool_generation.load(Ordering::Acquire),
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
        let slot = pool.acquire(self.inner.cpu)?;
        Some(AcquiredTarget::new(
            pool.generation,
            slot,
            pool.size,
            Box::new(SlotLease {
                pool,
                slot,
                cpu: self.inner.cpu,
                outlet: self.inner.outlet.clone(),
                alive: self.inner.alive.clone(),
            }),
        ))
    }
}

/// One slot's lease: it unlocks a CPU mapping and reports the target back
/// through the host's outlet.
struct SlotLease {
    /// The generation the slot belongs to; keeps its surfaces alive past a
    /// resize.
    pool: Arc<GenerationPool>,
    /// Which of the generation's slots this lease holds.
    slot: usize,
    /// Whether the slot is mapped for a CPU source.
    cpu: bool,
    /// The host's presentation path.
    outlet: FrameOutlet,
    /// The host's liveness flag.
    alive: Arc<AtomicBool>,
}

impl SlotLease {
    /// Returns the slot unused, unlocking a CPU mapping first.
    fn return_to_pool(self) {
        if self.cpu {
            self.pool.slots[self.slot].surface.unlock();
        }
        self.pool.release(self.slot);
    }
}

impl TargetLease for SlotLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        let slot = &self.pool.slots[self.slot];
        if self.cpu {
            let base = slot.surface.base_address();
            let len = slot.surface.alloc_size();
            let padded_bytes_per_row = slot.surface.bytes_per_row();
            // SAFETY: the caller holds the CPU lock (`GenerationPool::acquire`
            // took it), the allocation covers `alloc_size` bytes, and the
            // slice is tied to this lease's `&mut self`. No other thread
            // maps the surface while it is checked out.
            let bytes = unsafe { std::slice::from_raw_parts_mut(base, len) };
            TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            }
        } else {
            TargetHandle::IoSurface(slot.surface.ptr())
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        if !matches!(completion.sync, TargetSync::Ready) {
            this.return_to_pool();
            return Err(RenderError::invalid(
                "the macOS presenter composites only a synchronously ready target",
            ));
        }
        // The presenter reads the pixels, so a CPU mapping must be released
        // before the delivery reaches it.
        if this.cpu {
            this.pool.slots[this.slot].surface.unlock();
        }
        if !this.alive.load(Ordering::Acquire) {
            // The host tore down between acquire and submit: the layer will
            // never take the frame, so release the slot and report success
            // (a stage 1 present on a dead host is dropped silently too).
            this.pool.release(this.slot);
            return Ok(());
        }
        this.outlet.set_generation(completion.source_generation);
        let size = this.pool.size;
        let ptr = this.pool.slots[this.slot].surface.ptr();
        let release = Arc::clone(&this.pool);
        let presented = Arc::clone(&this.pool);
        let slot = this.slot;
        // SAFETY: the generation pool owns the surface and both hooks keep
        // it alive until the delivery drops; the presenter reads the pixels
        // only while the delivery is borrowed.
        let frame = Frame::Surface(unsafe { SharedSurface::from_raw(ptr, size) });
        this.outlet.present_with_hooks(
            frame,
            move || release.release(slot),
            move || presented.commit(slot),
        );
        Ok(())
    }

    fn release(self: Box<Self>) {
        (*self).return_to_pool();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nsh_render_core::{FrameDelivery, FrameSink};

    use super::*;

    /// A sink that holds deliveries so a test decides when the mailbox
    /// presents them, supersedes them or tears them down.
    struct Harness {
        pool: MacTargetPool,
        alive: Arc<AtomicBool>,
        deliveries: Arc<Mutex<Vec<FrameDelivery>>>,
    }

    impl Harness {
        /// A GPU (zero-copy) pool at `size` with the given depth and format.
        fn gpu(slot_count: usize, format: FrameFormat, color_space: ColorSpace) -> Self {
            let hint = TargetHint::new(format, color_space, AlphaMode::Opaque, slot_count);
            let capabilities = SourceCapabilities::iosurface()
                .with_format(format)
                .with_color_space(color_space);
            Self::new(hint, capabilities, PhysicalSize::new(8, 4))
        }

        /// A pool with exactly `slots` slots in the given mode.
        fn new(hint: TargetHint, capabilities: SourceCapabilities, size: PhysicalSize) -> Self {
            let deliveries = Arc::new(Mutex::new(Vec::new()));
            let sink: FrameSink = {
                let deliveries = Arc::clone(&deliveries);
                Arc::new(move |delivery| {
                    deliveries
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push(delivery)
                })
            };
            let alive = Arc::new(AtomicBool::new(true));
            let pool = MacTargetPool::new(
                hint,
                capabilities,
                size,
                FrameOutlet::new(sink),
                Arc::clone(&alive),
            );
            Self {
                pool,
                alive,
                deliveries,
            }
        }

        /// Takes the one queued delivery.
        fn take(&self) -> FrameDelivery {
            let mut deliveries = self
                .deliveries
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            assert_eq!(deliveries.len(), 1, "exactly one delivery is queued");
            deliveries.pop().expect("a queued delivery")
        }

        /// Settles the queued delivery the way the main queue would:
        /// `confirm` runs the present hook, and the drop always runs the
        /// release hook.
        fn settle(&self, confirm: bool) {
            let mut delivery = self.take();
            if confirm {
                delivery.confirm_presented();
            }
            drop(delivery);
        }
    }

    fn submit(target: AcquiredTarget) {
        target
            .submit(TargetCompletion::ready(0))
            .expect("a ready target submits");
    }

    #[test]
    fn every_slot_can_be_acquired_and_dropping_one_frees_it() {
        let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let description = harness.pool.description();
        assert_eq!(description.slot_count, TARGET_SLOTS);

        let mut targets = Vec::new();
        for _ in 0..description.slot_count {
            targets.push(harness.pool.acquire().expect("every slot is free at first"));
        }
        let mut indices: Vec<usize> = targets.iter().map(AcquiredTarget::slot_index).collect();
        indices.sort_unstable();
        indices.dedup();
        assert_eq!(indices.len(), description.slot_count, "distinct slots");
        assert!(
            harness.pool.acquire().is_none(),
            "an exhausted pool hands out nothing"
        );

        // A source that abandons a frame returns its slot at once, without
        // waiting for the main queue.
        drop(targets.pop());
        assert!(
            harness.pool.acquire().is_some(),
            "an abandoned target is immediately reusable"
        );
    }

    #[test]
    fn confirming_a_frame_commits_its_slot_and_retires_the_previous_one() {
        let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let first = harness.pool.acquire().expect("the first slot");
        let first_slot = first.slot_index();
        // Free the second slot so the only one in flight is `first`.
        let second = harness.pool.acquire().expect("the second slot");
        let second_slot = second.slot_index();
        assert_ne!(first_slot, second_slot);
        drop(second);

        submit(first);
        harness.settle(true);

        // The committed slot is protected; the other is the one acquired.
        let next = harness.pool.acquire().expect("the free slot");
        assert_eq!(next.slot_index(), second_slot);
        assert_ne!(next.slot_index(), first_slot);
        assert!(
            harness.pool.acquire().is_none(),
            "the on-screen slot is not re-acquired while the other is held"
        );

        // Committing the second slot retires the first, which becomes free.
        submit(next);
        harness.settle(true);
        let reused = harness.pool.acquire().expect("the retired slot");
        assert_eq!(reused.slot_index(), first_slot);
    }

    #[test]
    fn a_superseded_submission_frees_its_slot_without_touching_the_screen() {
        let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let shown = harness.pool.acquire().expect("the first slot");
        let shown_slot = shown.slot_index();
        submit(shown);
        harness.settle(true);

        let superseded = harness.pool.acquire().expect("the other slot");
        let superseded_slot = superseded.slot_index();
        assert_ne!(shown_slot, superseded_slot);
        submit(superseded);
        // The mailbox coalesced the delivery: the release hook runs, the
        // present hook does not.
        harness.settle(false);

        let again = harness.pool.acquire().expect("the superseded slot returns");
        assert_eq!(again.slot_index(), superseded_slot);
        assert_ne!(
            again.slot_index(),
            shown_slot,
            "a superseded frame never becomes the on-screen slot"
        );
    }

    #[test]
    fn a_resize_rebuilds_the_pool_and_old_targets_stay_safe() {
        let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let before = harness.pool.description();
        let dropped = harness.pool.acquire().expect("an old-generation slot");
        let submitted = harness.pool.acquire().expect("another old-generation slot");

        let new_size = PhysicalSize::new(16, 12);
        harness.pool.resize(new_size);
        let after = harness.pool.description();
        assert_eq!(after.pool_generation, before.pool_generation + 1);
        assert_eq!(after.size, new_size);

        let fresh = harness.pool.acquire().expect("a new-generation slot");
        assert_eq!(fresh.pool_generation(), after.pool_generation);
        assert_eq!(fresh.size(), new_size);

        // An abandoned old target releases into its own generation.
        drop(dropped);
        // A submitted old target presents normally and commits in its own
        // generation; it must not disturb the new generation's slots.
        submit(submitted);
        let mut delivery = harness.take();
        assert_eq!(
            delivery.frame.size(),
            before.size,
            "the old generation presents at its own extent"
        );
        delivery.confirm_presented();
        drop(delivery);

        let another = harness
            .pool
            .acquire()
            .expect("the new generation is intact");
        assert_eq!(another.pool_generation(), after.pool_generation);
        assert_ne!(another.slot_index(), fresh.slot_index());
        drop(another);
        drop(fresh);
        // Both new-generation slots are free again.
        let first_free = harness.pool.acquire().expect("a free new slot");
        let second_free = harness.pool.acquire().expect("the other free new slot");
        assert_ne!(first_free.slot_index(), second_free.slot_index());
        assert!(harness.pool.acquire().is_none());
    }

    #[test]
    fn an_empty_resize_suspends_acquisition_until_a_real_one() {
        let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let before = harness.pool.description();

        harness.pool.resize(PhysicalSize::new(0, 0));
        let empty = harness.pool.description();
        assert_eq!(empty.pool_generation, before.pool_generation + 1);
        assert!(empty.size.is_empty());
        assert!(harness.pool.acquire().is_none());

        harness.pool.resize(PhysicalSize::new(6, 5));
        let restored = harness.pool.description();
        assert_eq!(restored.pool_generation, empty.pool_generation + 1);
        assert_eq!(restored.size, PhysicalSize::new(6, 5));
        let target = harness
            .pool
            .acquire()
            .expect("a real size restores the pool");
        assert_eq!(target.size(), PhysicalSize::new(6, 5));
    }

    #[test]
    fn cpu_mode_maps_the_surface_in_the_granted_format() {
        let size = PhysicalSize::new(4, 3);
        let hint = TargetHint::new(
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            TARGET_SLOTS,
        );
        let harness = Harness::new(hint, SourceCapabilities::readback(), size);
        let description = harness.pool.description();
        assert_eq!(description.format, FrameFormat::Rgba8);

        let mut target = harness.pool.acquire().expect("a CPU target");
        let (stride, height, width) = {
            let TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } = target.handle()
            else {
                panic!("a readback source is handed CPU pixels");
            };
            assert!(
                padded_bytes_per_row as usize >= width_bytes(description.size.width),
                "the stride covers a packed row"
            );
            let height = description.size.height as usize;
            let width = description.size.width as usize;
            let stride = padded_bytes_per_row as usize;
            bytes[0..4].copy_from_slice(&[10, 20, 30, 255]);
            let last = (height - 1) * stride + (width - 1) * 4;
            bytes[last..last + 4].copy_from_slice(&[40, 50, 60, 255]);
            (stride, height, width)
        };
        submit(target);

        let delivery = harness.take();
        let Frame::Surface(surface) = &delivery.frame else {
            panic!("a target presents as an IOSurface");
        };
        // SAFETY: the delivery holds the surface for this call.
        let raw = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
        assert_eq!(
            raw.pixel_format(),
            RGBA as u32,
            "the surface tag matches the granted RGBA8 format"
        );
        assert_eq!(raw.bytes_per_element(), 4);
        assert_eq!(raw.bytes_per_row(), stride);
        assert!(raw.alloc_size() >= stride * height);

        let options = IOSurfaceLockOptions::ReadOnly;
        let mut seed = 0_u32;
        // SAFETY: a live surface the delivery keeps alive, locked read-only.
        assert_eq!(unsafe { raw.lock(options, &mut seed) }, 0);
        let base = raw.base_address().as_ptr().cast::<u8>();
        let row = raw.bytes_per_row();
        // SAFETY: the rows below lie inside the allocation.
        let first = unsafe { std::slice::from_raw_parts(base, 4) };
        assert_eq!(
            first,
            [10, 20, 30, 255],
            "the source's bytes reach the surface in RGBA order"
        );
        let last = unsafe {
            std::slice::from_raw_parts(base.add((height - 1) * row + (width - 1) * 4), 4)
        };
        assert_eq!(last, [40, 50, 60, 255]);
        // SAFETY: matching unlock of the lock taken above.
        assert_eq!(unsafe { raw.unlock(options, &mut seed) }, 0);
        drop(delivery);
    }

    #[test]
    fn an_hdr_pool_allocates_half_float_surfaces() {
        let hint = TargetHint::new(
            FrameFormat::Rgba16Float,
            ColorSpace::Hdr,
            AlphaMode::Opaque,
            TARGET_SLOTS,
        );
        let capabilities = SourceCapabilities::iosurface()
            .with_format(FrameFormat::Rgba16Float)
            .with_color_space(ColorSpace::Hdr);
        let harness = Harness::new(hint, capabilities, PhysicalSize::new(4, 2));
        let description = harness.pool.description();
        assert_eq!(description.format, FrameFormat::Rgba16Float);
        assert_eq!(description.color_space, ColorSpace::Hdr);
        assert_eq!(description.bytes_per_target(), 4 * 2 * 8);

        let mut target = harness.pool.acquire().expect("an HDR target");
        let TargetHandle::IoSurface(ptr) = target.handle() else {
            panic!("a zero-copy source is handed an IOSurface");
        };
        // SAFETY: the lease keeps the surface alive for this borrow.
        let raw = unsafe { ptr.cast::<IOSurfaceRef>().as_ref() };
        assert_eq!(raw.bytes_per_element(), 8);
        assert_eq!(raw.pixel_format(), RGHA as u32);
        assert!(raw.bytes_per_row() >= 4 * 8);
        assert!(raw.alloc_size() >= 4 * 2 * 8);
    }

    #[test]
    fn shutdown_stops_handing_out_and_presenting_slots() {
        let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
        let target = harness.pool.acquire().expect("a target before shutdown");
        harness.pool.shutdown();
        assert!(!harness.alive.load(Ordering::Acquire));
        assert!(harness.pool.acquire().is_none());

        // A target acquired before teardown submits cleanly, releasing its
        // slot without queuing a delivery for a dead host.
        target
            .submit(TargetCompletion::ready(0))
            .expect("a dead host accepts and releases a target");
        assert!(
            harness
                .deliveries
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .is_empty(),
            "a torn-down host queues no frame"
        );
    }

    /// The bytes a packed row of `width` RGBA8 texels occupies.
    fn width_bytes(width: u32) -> usize {
        width as usize * 4
    }
}
