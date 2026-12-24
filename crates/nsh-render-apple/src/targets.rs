//! The host-owned target pool: IOSurface slots a source renders into.
//!
//! Stage 1 has the source own its presentation memory. This pool inverts the
//! flow for a source attached with
//! [`ViewBinding::targets`](nsh_render_core::ViewBinding::targets): the host
//! makes the IOSurfaces, hands one out on
//! [`Targets::acquire`], and the source
//! submits it back once its pixels are ready. The pool then routes the
//! surface through the host's [`FrameOutlet`] exactly like a stage 1 frame,
//! so the coalescing mailbox, the main-thread presenter, statistics and
//! captures need no second code path.
//!
//! The granted format is the one Core Animation composites natively: `'BGRA'`
//! for 8-bit SDR and `'RGhA'` half-float for HDR. A CPU source that hinted
//! `RGBA8` therefore writes BGRA8 straight into the mapped surface, matching
//! [`crate::cpu`] and the wgpu presenter's IOSurface path.
//!
//! # Slot lifecycle
//!
//! A slot is *borrowed* from the moment [`AppleTargetPool::acquire`] hands it
//! out until the delivery that carries it is dropped: a submitted target is
//! still borrowed while it waits in the mailbox, and an unsubmitted one is
//! released the moment its [`AcquiredTarget`]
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

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, Frame, FrameFormat, FrameOutlet, MAX_TARGET_SLOTS,
    MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderError, SharedSurface, SourceCapabilities,
    TARGET_SLOTS, TargetCompletion, TargetDescription, TargetHandle, TargetHint, TargetLease,
    TargetSync, Targets,
};

use crate::iosurface::{OwnedSurface, SurfaceLayout};

/// One slot of a target generation.
struct Slot {
    /// The surface this slot hands out.
    surface: OwnedSurface,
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
    fn new(
        generation: u64,
        size: PhysicalSize,
        layout: SurfaceLayout,
        slot_count: usize,
    ) -> Option<Self> {
        let slots = (0..slot_count)
            .map(|_| {
                Some(Slot {
                    surface: OwnedSurface::create(size, layout)?,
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
    /// that slot and tries the remaining free slots, so one busy or unmappable
    /// surface does not fail the whole acquire.
    fn acquire(&self, cpu: bool) -> Option<usize> {
        for (index, slot) in self.slots.iter().enumerate() {
            // Claim the slot *before* consulting `on_screen`/`is_in_use`:
            // while `borrowed` is true no delivery for this slot is live, so
            // `commit` (which only runs from a live delivery's present hook)
            // cannot mark it on screen concurrently. Checking first would
            // let a commit land in the window between the check and the CAS.
            if slot
                .borrowed
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            if slot.on_screen.load(Ordering::Acquire) || slot.surface.is_in_use() {
                slot.borrowed.store(false, Ordering::Release);
                continue;
            }
            if cpu {
                if !slot.surface.lock() {
                    slot.borrowed.store(false, Ordering::Release);
                    continue;
                }
                if slot.surface.base_address().is_null() {
                    slot.surface.unlock();
                    slot.borrowed.store(false, Ordering::Release);
                    continue;
                }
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
    /// The granted texel format, which is what the host can composite.
    format: FrameFormat,
    /// The granted color space.
    color_space: ColorSpace,
    /// The granted alpha mode.
    alpha: AlphaMode,
    /// The granted pool depth.
    slot_count: usize,
    /// The allocation layout the granted format implies.
    layout: SurfaceLayout,
    /// The current generation and extent, swapped together under one lock.
    state: Mutex<PoolState>,
}

/// The current generation and the extent it was built at.
struct PoolState {
    /// The generation number handed out with acquired targets and
    /// descriptions.
    pool_generation: u64,
    /// The current physical extent; empty while rendering is suspended.
    size: PhysicalSize,
    /// The slots a source may acquire, absent when the extent is empty or
    /// the allocation failed.
    current: Option<Arc<GenerationPool>>,
}

/// The Apple host-owned target pool.
///
/// One pool backs one attached view. It is cheap to clone (the clone shares
/// the same slots) so the host can keep one reference and put another in the
/// view binding and the view's resize path.
#[derive(Clone)]
pub struct AppleTargetPool {
    inner: Arc<Inner>,
}

impl AppleTargetPool {
    /// Builds the pool a source's hint asks for, granting the host's
    /// presentation format.
    ///
    /// The depth is the hint's, clamped to the contract's range. The grant is
    /// Core Animation's native formats regardless of the hint: `'BGRA'` for
    /// SDR (even when the source hinted `Rgba8`) and `'RGhA'` half-float for
    /// an HDR hint. A zero-sized view starts with no slots and hands out none
    /// until the first non-empty [`Self::resize`].
    pub fn new(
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
        // Grant the format Core Animation composites natively. A raw `'RGBA'`
        // surface risks blank or miscolored composition on the window server;
        // a CPU source happily writes BGRA8 into the mapped slot instead.
        let format =
            if hint.format == FrameFormat::Rgba16Float || hint.color_space == ColorSpace::Hdr {
                FrameFormat::Rgba16Float
            } else {
                FrameFormat::Bgra8
            };
        let layout = SurfaceLayout::new(format, hint.color_space);
        let current = if size.is_empty() {
            None
        } else {
            match GenerationPool::new(1, size, layout, slot_count) {
                Some(pool) => Some(Arc::new(pool)),
                None => {
                    log::warn!("the Apple target pool could not allocate its IOSurfaces");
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
                format,
                color_space: hint.color_space,
                alpha: hint.alpha,
                slot_count,
                layout,
                state: Mutex::new(PoolState {
                    pool_generation: 1,
                    size,
                    current,
                }),
            }),
        }
    }

    /// Changes the physical extent, rebuilding the slots when it differs.
    ///
    /// A no-op for the same extent. An empty extent drops the active
    /// generation and bumps the generation number; a non-empty one builds a
    /// fresh generation at the new size. The old generation's surfaces stay
    /// alive through the leases, deliveries and layer that still hold them.
    pub fn resize(&self, size: PhysicalSize) {
        if !self.inner.alive.load(Ordering::Acquire) {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // Teardown sets `alive` before taking the state lock; re-check after
        // locking so a resize racing shutdown never rebuilds slots.
        if !self.inner.alive.load(Ordering::Acquire) {
            return;
        }
        // A same-size resize is a no-op unless the extent is empty or the
        // previous allocation failed: a transient failure must not wedge the
        // pool at that extent permanently.
        if size == state.size && (size.is_empty() || state.current.is_some()) {
            return;
        }
        state.pool_generation += 1;
        let generation = state.pool_generation;
        state.size = size;
        state.current = if size.is_empty() {
            None
        } else {
            match GenerationPool::new(generation, size, self.inner.layout, self.inner.slot_count) {
                Some(pool) => Some(Arc::new(pool)),
                None => {
                    log::warn!("the Apple target pool could not rebuild its IOSurfaces");
                    None
                }
            }
        };
    }

    /// Tears the pool down: no later acquire hands out a slot and a
    /// submitted target is released instead of presented.
    pub fn shutdown(&self) {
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

impl Targets for AppleTargetPool {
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
                "the Apple presenter composites only a synchronously ready target",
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
        // A CPU source wrote into a host-owned IOSurface, matching the
        // stage 2 CPU paths on Linux and Windows: the presenter reports it as
        // an upload, not as a GPU zero-copy handoff. A GPU source keeps the
        // zero-copy IOSurface marker.
        // SAFETY: the generation pool owns the surface and both hooks keep it
        // alive until the delivery drops; the presenter reads the pixels only
        // while the delivery is borrowed.
        let surface = if this.cpu {
            unsafe { SharedSurface::uploaded(ptr, size) }
        } else {
            unsafe { SharedSurface::from_raw(ptr, size) }
        };
        let frame = Frame::Surface(surface);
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
mod tests;
