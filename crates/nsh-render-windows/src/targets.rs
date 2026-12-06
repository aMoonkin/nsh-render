//! The host-owned target pool: Windows shared-texture slots a source renders
//! into.
//!
//! Stage 1 has the source own its presentation memory. This pool inverts the
//! flow for a source attached with
//! [`ViewBinding::targets`](nsh_render_core::ViewBinding::targets): the host
//! creates a generation of slots, hands one out on
//! [`Targets::acquire`](nsh_render_core::Targets::acquire), and the source
//! renders into it and submits it back.
//!
//! Two kinds of slot back a generation, chosen by the source's preferred
//! presentation mode. A GPU source gets D3D11 shared textures and two shared
//! fences; its D3D12 worker opens the NT handles, renders into the texture
//! and submits it once its GPU work is queued. A CPU source (its preferred
//! mode is readback) gets host-owned pixel buffers instead: it writes its
//! rows straight into the memory the lease exposes and submits a ready
//! target, which the host uploads into its own snapshot with one
//! `UpdateSubresource`. The format is `Rgba8` in that case — the layout of
//! the host's D3D11 snapshot — so no channel swizzle is needed.
//!
//! # Handles and ownership
//!
//! A generation pool *owns* every NT handle it exports — one per texture and
//! one per fence — and closes them exactly once in
//! [`WindowsGenerationPool`]'s `Drop`. [`TargetHandle::SharedD3d12`] hands out
//! *borrowed* raw handles that are valid for the acquired target's lifetime
//! (the lease keeps the generation alive). On the D3D12 side,
//! `ID3D12Device::OpenSharedHandle` opens a new COM reference without taking
//! ownership of the NT handle, so the source never closes one.
//!
//! # Synchronisation
//!
//! Two shared fences order a frame between the devices, with no CPU wait:
//! the source signals `produced` on its D3D12 queue once the frame's writes
//! are submitted; the host's D3D11 context waits for that value on the GPU,
//! copies the texture into the window's snapshot and signals `consumed`; the
//! source may render into the slot again only after `consumed` reached the
//! value the host recorded. The host records that value and clears the slot's
//! `borrowed` bit after *enqueueing* the consumed signal — the source's
//! `GetCompletedValue` check is what holds it until the GPU actually passes.
//!
//! # Slot lifecycle
//!
//! A slot is borrowed from [`Targets::acquire`] until the host consumes the
//! frame it carried (or the frame is superseded before a paint). Claiming a
//! slot is a compare-and-swap *before* the consumed-fence check (or the CPU
//! buffer is taken), so two acquirers can never both observe it free. A
//! resize or a replaced device builds a fresh generation and swaps it in;
//! the old generation stays alive through the leases, the pending submission
//! and the host's own references, so a target acquired before the rebuild is
//! released safely — never into the new generation.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use nsh_render_core::{
    AcquiredTarget, AdapterLuid, AlphaMode, ColorSpace, FrameFormat, MAX_TARGET_SLOTS,
    MIN_TARGET_SLOTS, PhysicalSize, PresentMode, RenderError, SourceCapabilities, TARGET_SLOTS,
    TargetCompletion, TargetDescription, TargetHandle, TargetHint, TargetLease, TargetSync,
    Targets,
};

use crate::presenter::shared::HostDevices;

mod cpu_generation;
mod generation;
mod resources;

pub(crate) use cpu_generation::CpuGenerationPool;
pub(crate) use generation::WindowsGenerationPool;

/// The storage behind one pool generation.
///
/// A source's preferred presentation mode picks exactly one backing: a GPU
/// source renders into shared textures, a CPU source into host-owned pixels.
/// The enum makes that a single value the pool, the pending submission and
/// the host's paint dispatch on, rather than a pair of mutually exclusive
/// `Option`s.
#[derive(Clone)]
pub(crate) enum GenerationBacking {
    /// D3D11 shared textures a GPU source renders into.
    Shared(Arc<WindowsGenerationPool>),
    /// Host-owned pixel buffers a CPU source writes into.
    Cpu(Arc<CpuGenerationPool>),
}

impl GenerationBacking {
    /// The generation number handed out with acquired targets.
    fn generation(&self) -> u64 {
        match self {
            Self::Shared(pool) => pool.generation(),
            Self::Cpu(pool) => pool.generation(),
        }
    }

    /// Returns a slot the host will not present to its pool.
    fn release(&self, slot: usize) {
        match self {
            Self::Shared(pool) => pool.release(slot),
            Self::Cpu(pool) => pool.release_slot(slot),
        }
    }
}

/// One submitted host frame waiting for the window's next paint.
pub(crate) struct PendingSubmission {
    /// The generation the frame was rendered into; keeps it alive past a
    /// rebuild.
    pub(crate) pool: GenerationBacking,
    /// Which slot carries the frame.
    pub(crate) slot: usize,
    /// The `produced` value the source signalled (`0` for a CPU frame,
    /// which needs no fence).
    pub(crate) value: u64,
    /// The source device generation that drew the frame.
    pub(crate) source_generation: u64,
    /// The host-side presentation serial (for capture diagnostics).
    pub(crate) serial: u64,
}

/// The state shared by the pool and every generation it hands out.
struct Inner {
    /// The host's liveness flag, shared with the presenter: a torn-down host
    /// hands out and accepts nothing.
    alive: Arc<AtomicBool>,
    /// Asks the window for a paint when a frame is submitted.
    redraw: Arc<dyn Fn() + Send + Sync>,
    /// The granted texel format.
    format: FrameFormat,
    /// The granted color space.
    color_space: ColorSpace,
    /// The granted alpha mode.
    alpha: AlphaMode,
    /// Whether this pool serves a CPU source: its slots are host-owned pixel
    /// buffers rather than D3D11 shared textures.
    cpu: bool,
    /// The granted pool depth.
    slot_count: usize,
    /// The current generation and extent.
    ///
    /// Lock order: always `state` before `pending`, so a rebuild that drops
    /// the current generation and the pending submission cannot deadlock
    /// against a paint that takes both.
    state: Mutex<PoolState>,
    /// The newest submission no paint has taken yet.
    pending: Mutex<Option<PendingSubmission>>,
    /// The host presentation serial, monotonic for the pool's lifetime.
    next_serial: AtomicU64,
}

/// The current generation and the extent it was built at.
struct PoolState {
    /// The generation number handed out with acquired targets and
    /// descriptions.
    pool_generation: u64,
    /// The current physical extent; empty while rendering is suspended.
    size: PhysicalSize,
    /// The window device the current generation was built on.
    device_identity: usize,
    /// The adapter both devices must share.
    luid: AdapterLuid,
    /// The slots a source may acquire, absent when the extent is empty or
    /// the allocation failed.
    current: Option<GenerationBacking>,
}

/// The Windows host-owned target pool.
///
/// One pool backs one attached view. It is cheap to clone (the clone shares
/// the same slots) so the host can keep one reference and put another in the
/// view binding and the view's resize path.
#[derive(Clone)]
pub(crate) struct WindowsTargetPool {
    inner: Arc<Inner>,
}

impl WindowsTargetPool {
    /// Builds the pool a source's hint asks for, granting the host's
    /// presentation format.
    ///
    /// The depth is the hint's, clamped to the contract's range. A GPU
    /// source's grant is `Rgba16Float` for an HDR hint and `Rgba8` otherwise,
    /// the two formats a D3D11/D3D12 shared texture is created in here. A CPU
    /// source (its preferred mode is readback) gets host-owned `Rgba8` pixel
    /// buffers instead, tightly packed, which is exactly the layout of the
    /// host's D3D11 snapshot — no channel swizzle.
    pub(crate) fn new(
        hint: TargetHint,
        capabilities: SourceCapabilities,
        size: PhysicalSize,
        host: &HostDevices,
        alive: Arc<AtomicBool>,
        redraw: Arc<dyn Fn() + Send + Sync>,
    ) -> Option<Self> {
        let cpu = capabilities.preferred == PresentMode::Readback;
        let slot_count = if hint.slot_count == 0 {
            TARGET_SLOTS
        } else {
            hint.slot_count
        }
        .clamp(MIN_TARGET_SLOTS, MAX_TARGET_SLOTS);
        let (format, color_space) = if cpu {
            // The host's snapshot is `DXGI_FORMAT_R8G8B8A8_UNORM` and sRGB:
            // a CPU source writes RGBA8 straight into it.
            (FrameFormat::Rgba8, ColorSpace::Srgb)
        } else {
            let format =
                if hint.format == FrameFormat::Rgba16Float || hint.color_space == ColorSpace::Hdr {
                    FrameFormat::Rgba16Float
                } else {
                    FrameFormat::Rgba8
                };
            (format, hint.color_space)
        };
        let current = if size.is_empty() {
            None
        } else {
            match build_generation(cpu, host, 1, size, format, slot_count) {
                Some(backing) => Some(backing),
                None => {
                    log::warn!(
                        "nsh-render-windows: the host target pool could not allocate its \
                         presentation storage; the source keeps its own presentation memory"
                    );
                    return None;
                }
            }
        };
        Some(Self {
            inner: Arc::new(Inner {
                alive,
                redraw,
                format,
                color_space,
                alpha: hint.alpha,
                cpu,
                slot_count,
                state: Mutex::new(PoolState {
                    pool_generation: 1,
                    size,
                    device_identity: host.identity as usize,
                    luid: host.luid,
                    current,
                }),
                pending: Mutex::new(None),
                next_serial: AtomicU64::new(1),
            }),
        })
    }

    /// Changes the physical extent or the window device, rebuilding the
    /// generation when either differs.
    ///
    /// A no-op while the extent and device still match. An empty extent
    /// drops the active generation and bumps the generation number; a
    /// non-empty one builds a fresh generation. A pending submission of the
    /// generation being replaced is dropped and its slot released. The old
    /// generation's textures stay alive through the leases that still hold
    /// them.
    pub(crate) fn resize_or_rebuild(&self, host: &HostDevices, size: PhysicalSize) {
        if !self.inner.alive.load(Ordering::Acquire) {
            return;
        }
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let identity = host.identity as usize;
        // An empty extent with the same device is already settled: `current`
        // is legitimately `None` there, and re-entering this path for every
        // 0x0 resize (a minimized window reports one per frame) would bump
        // `pool_generation` spuriously and drop the pending submission.
        if state.size == size
            && state.device_identity == identity
            && (size.is_empty() || state.current.is_some())
        {
            return;
        }
        state.pool_generation = state.pool_generation.saturating_add(1);
        let generation = state.pool_generation;
        state.size = size;
        state.device_identity = identity;
        state.luid = host.luid;
        drop_pending(&self.inner.pending);
        state.current = if size.is_empty() {
            None
        } else {
            match build_generation(
                self.inner.cpu,
                host,
                generation,
                size,
                self.inner.format,
                self.inner.slot_count,
            ) {
                Some(backing) => Some(backing),
                None => {
                    log::warn!(
                        "nsh-render-windows: the host target pool could not rebuild its \
                         presentation storage"
                    );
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
        state.current = None;
        drop_pending(&self.inner.pending);
    }

    /// Takes the newest submission a paint has not consumed yet.
    ///
    /// A submission of a generation the pool has since replaced is released
    /// unused: its extent or device is no longer the one the window shows.
    pub(crate) fn take_pending(&self) -> Option<PendingSubmission> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()?;
        if state.current.as_ref().map(GenerationBacking::generation)
            != Some(pending.pool.generation())
        {
            pending.pool.release(pending.slot);
            return None;
        }
        Some(pending)
    }
}

impl Targets for WindowsTargetPool {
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
        match pool {
            GenerationBacking::Shared(pool) => {
                let slot = pool.claim_slot()?;
                let value = pool.next_value();
                Some(AcquiredTarget::new(
                    pool.generation(),
                    slot,
                    pool.size(),
                    Box::new(SharedSlotLease {
                        inner: self.inner.clone(),
                        pool,
                        slot,
                        value,
                    }),
                ))
            }
            GenerationBacking::Cpu(pool) => {
                let (slot, pixels) = pool.claim_slot()?;
                Some(AcquiredTarget::new(
                    pool.generation(),
                    slot,
                    pool.size(),
                    Box::new(CpuSlotLease {
                        inner: self.inner.clone(),
                        pool,
                        slot,
                        pixels,
                    }),
                ))
            }
        }
    }

    fn adapter_luid(&self) -> Option<AdapterLuid> {
        let state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        Some(state.luid)
    }
}

/// One shared-texture slot's lease: it reports the shared handles and
/// submits the frame back to the window's paint.
struct SharedSlotLease {
    /// The state shared with the pool: the submission queue and liveness.
    inner: Arc<Inner>,
    /// The generation the slot belongs to; keeps its resources alive past a
    /// rebuild.
    pool: Arc<WindowsGenerationPool>,
    /// Which of the generation's slots this lease holds.
    slot: usize,
    /// The `produced` value the source must signal for this frame.
    value: u64,
}

impl TargetLease for SharedSlotLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::SharedD3d12 {
            texture_handle: self.pool.texture_handle(self.slot),
            produced_fence: self.pool.produced_handle(),
            consumed_fence: self.pool.consumed_handle(),
            next_fence_value: self.value,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        let TargetSync::FenceValue(value) = completion.sync else {
            this.pool.release(this.slot);
            return Err(RenderError::invalid(
                "the Windows presenter composites only a target signalled through its produced \
                 fence",
            ));
        };
        if value != this.value {
            this.pool.release(this.slot);
            return Err(RenderError::invalid(format!(
                "the Windows target was acquired for fence value {} but submitted with {value}",
                this.value
            )));
        }
        if !this.inner.alive.load(Ordering::Acquire) {
            // The host tore down between acquire and submit: no paint will
            // take the frame, so release the slot and report success (a
            // stage 1 present on a dead host is dropped silently too).
            this.pool.release(this.slot);
            return Ok(());
        }
        let serial = this.inner.next_serial.fetch_add(1, Ordering::Relaxed);
        let pending = PendingSubmission {
            pool: GenerationBacking::Shared(Arc::clone(&this.pool)),
            slot: this.slot,
            value,
            source_generation: completion.source_generation,
            serial,
        };
        let previous = this
            .inner
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(pending);
        if let Some(previous) = previous {
            // A newer frame wins. The superseded slot returns at once; its
            // `last_submitted_value` is untouched because the host never
            // read it, and the worker's own queue already orders the next
            // render after the superseded frame's writes.
            previous.pool.release(previous.slot);
            log::debug!(
                "nsh-render-windows: host target frame {} (source generation {}) was \
                 superseded before a paint",
                previous.serial,
                previous.source_generation
            );
        }
        (this.inner.redraw)();
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.pool.release(self.slot);
    }
}

/// One CPU slot's lease: it hands out the pre-allocated pixels and submits
/// the frame back to the window's paint.
///
/// The buffer travels with the lease, not the slot: it is taken out on
/// acquire and put back on release or submit, so no per-frame allocation
/// happens and the pixels cannot be aliased while a source writes them.
struct CpuSlotLease {
    /// The state shared with the pool: the submission queue and liveness.
    inner: Arc<Inner>,
    /// The generation the slot belongs to; keeps its buffer alive past a
    /// rebuild.
    pool: Arc<CpuGenerationPool>,
    /// Which of the generation's slots this lease holds.
    slot: usize,
    /// The slot's pixels, owned by the lease until it releases or submits.
    pixels: Vec<u8>,
}

impl TargetLease for CpuSlotLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::CpuPixels {
            bytes: &mut self.pixels,
            padded_bytes_per_row: self.pool.padded_bytes_per_row(),
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        if !matches!(completion.sync, TargetSync::Ready) {
            this.pool.restore_and_release(this.slot, this.pixels);
            return Err(RenderError::invalid(
                "the Windows presenter composites only a synchronously ready CPU target",
            ));
        }
        if !this.inner.alive.load(Ordering::Acquire) {
            // The host tore down between acquire and submit: the frame will
            // never be presented, so return the buffer and report success.
            this.pool.restore_and_release(this.slot, this.pixels);
            return Ok(());
        }
        let serial = this.inner.next_serial.fetch_add(1, Ordering::Relaxed);
        // The buffer goes back into its slot while the slot stays borrowed:
        // the host's next paint is the only reader until it uploads.
        this.pool.store_and_keep_borrowed(this.slot, this.pixels);
        let pending = PendingSubmission {
            pool: GenerationBacking::Cpu(Arc::clone(&this.pool)),
            slot: this.slot,
            value: 0,
            source_generation: completion.source_generation,
            serial,
        };
        let previous = this
            .inner
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(pending);
        if let Some(previous) = previous {
            // A newer frame wins. The superseded slot's buffer was stored
            // with its submission, so freeing the slot is all it needs.
            previous.pool.release(previous.slot);
            log::debug!(
                "nsh-render-windows: host target frame {} (source generation {}) was \
                 superseded before a paint",
                previous.serial,
                previous.source_generation
            );
        }
        (this.inner.redraw)();
        Ok(())
    }

    fn release(self: Box<Self>) {
        let this = *self;
        this.pool.restore_and_release(this.slot, this.pixels);
    }
}

/// Builds one generation of the kind `cpu` selects: host-owned pixels for a
/// CPU source, shared textures otherwise.
fn build_generation(
    cpu: bool,
    host: &HostDevices,
    generation: u64,
    size: PhysicalSize,
    format: FrameFormat,
    slot_count: usize,
) -> Option<GenerationBacking> {
    if cpu {
        CpuGenerationPool::build(host, generation, size, slot_count)
            .map(|pool| GenerationBacking::Cpu(Arc::new(pool)))
    } else {
        WindowsGenerationPool::build(host, generation, size, format, slot_count)
            .map(|pool| GenerationBacking::Shared(Arc::new(pool)))
    }
}

/// Drops the pending submission, if any, releasing its slot without marking
/// it consumed.
fn drop_pending(pending: &Mutex<Option<PendingSubmission>>) {
    let previous = pending
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take();
    if let Some(previous) = previous {
        previous.pool.release(previous.slot);
    }
}

#[cfg(test)]
mod tests;
