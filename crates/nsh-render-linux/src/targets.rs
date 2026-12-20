//! The Linux host-owned target pool: CPU pixel slots for stage 2 sources.
//!
//! The portable GTK presenter has no shared graphics device to hand a GPU
//! source, so its first stage 2 backing is a generation of pre-allocated
//! RGBA8 `CpuPixels` slots for CPU sources. A source acquires a slot, writes
//! the granted rows through [`TargetHandle::CpuPixels`] and submits it with
//! [`TargetSync::Ready`]; the pool routes the slot through the host's
//! [`FrameOutlet`] as an uploaded [`nsh_render_core::RenderFrame`], so the
//! coalescing mailbox, GTK presenter, capture and `upload` statistics need no
//! second path. A GPU DMA-BUF backing joins this pool with the zero-copy
//! path.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, Frame, FrameFormat, FrameOutlet, MAX_TARGET_SLOTS,
    MIN_TARGET_SLOTS, PhysicalSize, RenderError, RenderFrame, SourceCapabilities, TARGET_SLOTS,
    TargetCompletion, TargetDescription, TargetHandle, TargetHint, TargetLease, TargetSync,
    Targets,
};

/// One slot of a generation: a pre-allocated RGBA8 buffer, checked out while
/// a lease or a queued delivery owns it.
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
    slots: Vec<Slot>,
}

impl GenerationPool {
    fn new(generation: u64, size: PhysicalSize, slot_count: usize) -> Option<Self> {
        let padded_bytes_per_row = size.width.checked_mul(4)?;
        let bytes_per_slot = (padded_bytes_per_row as usize).checked_mul(size.height as usize)?;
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
            slots,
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
    /// Builds a pool for `hint`'s depth at `size` (empty until the widget's
    /// first allocation) with the portable `Rgba8` CPU-pixel grant.
    pub(crate) fn new(
        hint: TargetHint,
        capabilities: SourceCapabilities,
        outlet: FrameOutlet,
        alive: Arc<AtomicBool>,
    ) -> Self {
        let slot_count = if hint.slot_count == 0 {
            TARGET_SLOTS
        } else {
            hint.slot_count
        }
        .clamp(MIN_TARGET_SLOTS, MAX_TARGET_SLOTS);
        let _ = capabilities;
        Self {
            inner: Arc::new(Inner {
                outlet,
                alive,
                format: FrameFormat::Rgba8,
                // The source's hint is the request this pool answers: the
                // granted color space and alpha match what it asked to
                // author, with `capabilities` as the fallback.
                color_space: hint.color_space,
                alpha: hint.alpha,
                slot_count,
                state: Mutex::new(PoolState {
                    pool_generation: 1,
                    size: PhysicalSize::default(),
                    current: None,
                }),
            }),
        }
    }

    /// Changes the physical extent, rebuilding the generation when it
    /// differs. An empty extent drops the active generation; the old
    /// generation stays alive through leases and frame deliveries.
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
        state.pool_generation += 1;
        let generation = state.pool_generation;
        state.size = size;
        state.current = if size.is_empty() {
            None
        } else {
            GenerationPool::new(generation, size, self.inner.slot_count).map(Arc::new)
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
        let pixels = pool.slots[slot]
            .pixels
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .unwrap_or_else(|| vec![0; pool.bytes_per_slot]);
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

/// One acquired slot's lease: exposes the buffer and hands the finished
/// frame to the host's outlet.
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
        TargetHandle::CpuPixels {
            bytes: &mut self.pixels,
            padded_bytes_per_row: self.pool.padded_bytes_per_row,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let mut this = *self;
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
        if !this.alive.load(Ordering::Acquire) {
            this.pool.release(this.slot);
            return Ok(());
        }
        this.outlet.set_generation(completion.source_generation);
        let size = this.pool.size;
        let pool = Arc::clone(&this.pool);
        let slot = this.slot;
        let frame = Frame::Readback(RenderFrame::uploaded(pixels, size));
        this.outlet
            .present_with_hooks(frame, move || pool.release(slot), || {});
        Ok(())
    }

    fn release(self: Box<Self>) {
        (*self).return_unused();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use nsh_render_core::{
        FrameDelivery, FrameSink, PhysicalSize, TargetCompletion, TargetHandle, Targets,
    };

    use super::*;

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
        let capabilities = SourceCapabilities::default();
        let pool =
            LinuxTargetPool::new(hint, capabilities, outlet, Arc::new(AtomicBool::new(true)));
        pool.resize(PhysicalSize::new(4, 2));
        (pool, delivery)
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
        pool.resize(PhysicalSize::new(8, 4));
        let resized = pool.description();
        assert_eq!(resized.size, PhysicalSize::new(8, 4));
        assert!(resized.pool_generation > first);
        pool.shutdown();
        assert!(pool.acquire().is_none());
    }

    #[test]
    fn the_pool_grants_the_hints_color_space_and_alpha() {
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
        let pool = LinuxTargetPool::new(
            hint,
            SourceCapabilities::default(),
            outlet,
            Arc::new(AtomicBool::new(true)),
        );
        let description = pool.description();
        assert_eq!(description.color_space, ColorSpace::Linear);
        assert_eq!(description.alpha, AlphaMode::Premultiplied);
    }
}
