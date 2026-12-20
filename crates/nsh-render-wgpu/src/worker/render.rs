//! Frame rendering and completion delivery.

use std::time::Instant;

#[cfg(any(target_vendor = "apple", target_os = "linux"))]
use std::sync::atomic::Ordering;

#[cfg(any(
    target_vendor = "apple",
    target_os = "windows",
    target_os = "linux",
    feature = "readback-frames",
    test
))]
use nsh_render_core::Frame;
#[cfg(any(target_os = "linux", feature = "readback-frames", test))]
use nsh_render_core::RenderFrame;
#[cfg(target_os = "windows")]
use nsh_render_core::SharedFrame;
#[cfg(target_vendor = "apple")]
use nsh_render_core::SharedSurface;
use nsh_render_core::{RenderError, TargetCompletion, protocol::codes};

use super::Worker;
use super::generation::{PresentationPool, stats_snapshot};
use crate::present::host::AcquireOutcome;
#[cfg(target_os = "linux")]
use crate::present::host::HostFrame;
use crate::present::{TargetBacking, TargetPool};
use crate::{RenderEvent, WgpuScene, WgpuTarget};

/// The three error scopes that wrap one Linux queue submit (including any
/// queued external signal semaphore), so a rejected submission is observed
/// instead of being swallowed by the uncaptured-error handler.
#[cfg(target_os = "linux")]
struct SubmitScopes {
    validation: wgpu::ErrorScopeGuard,
    out_of_memory: wgpu::ErrorScopeGuard,
    internal: wgpu::ErrorScopeGuard,
}

#[cfg(target_os = "linux")]
impl SubmitScopes {
    fn push(device: &wgpu::Device) -> Self {
        Self {
            validation: device.push_error_scope(wgpu::ErrorFilter::Validation),
            out_of_memory: device.push_error_scope(wgpu::ErrorFilter::OutOfMemory),
            internal: device.push_error_scope(wgpu::ErrorFilter::Internal),
        }
    }

    /// Pops the scopes and returns whether the submission was accepted.
    fn pop_ok(self) -> bool {
        let internal = pollster::block_on(self.internal.pop());
        let out_of_memory = pollster::block_on(self.out_of_memory.pop());
        let validation = pollster::block_on(self.validation.pop());
        if let Some(error) = validation.or(out_of_memory).or(internal) {
            log::warn!("nsh-render-wgpu: queue submission was rejected: {error}");
            false
        } else {
            true
        }
    }
}

/// Returns whether `index` names a submission the queue accepted.
///
/// `DeviceError::Lost` is never inserted into wgpu's error scopes, so a
/// submit into a lost/destroyed device still yields clean scopes; polling
/// the returned submission index reports `WrongSubmissionIndex` in that case
/// (or panics when the device handle is gone). A zero timeout only checks
/// the index without waiting for the GPU.
#[cfg(target_os = "linux")]
fn submission_accepted(
    device: &wgpu::Device,
    index: wgpu::SubmissionIndex,
    scopes: SubmitScopes,
) -> bool {
    scopes.pop_ok()
        && !matches!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                device.poll(wgpu::PollType::Wait {
                    submission_index: Some(index),
                    timeout: Some(std::time::Duration::ZERO),
                })
            })),
            Ok(Err(wgpu::PollError::WrongSubmissionIndex(..))) | Err(_)
        )
}

/// Submits `commands` on `queue`, capturing wgpu validation, OOM and internal
/// errors instead of letting the uncaptured-error handler log them unseen.
/// Returns `false` when the submission was rejected (in which case the HAL
/// queue never consumed any pending signal semaphore).
#[cfg(target_os = "linux")]
fn submit_checked(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    commands: Vec<wgpu::CommandBuffer>,
) -> bool {
    let scopes = SubmitScopes::push(device);
    let index = queue.submit(commands);
    submission_accepted(device, index, scopes)
}

/// The raw Vulkan image behind a DMA-BUF target texture.
#[cfg(target_os = "linux")]
fn dma_buf_image(texture: &wgpu::Texture) -> Option<ash::vk::Image> {
    // SAFETY: this only queries the device backend's texture type.
    let hal_texture = unsafe { texture.as_hal::<wgpu::hal::api::Vulkan>() }?;
    // SAFETY: the raw handle stays valid while the texture is alive; the
    // caller only reads the handle value and uses it before dropping it.
    Some(unsafe { hal_texture.raw_handle() })
}

impl<S: WgpuScene> Worker<S> {
    /// Emits a stats snapshot: the counters, the last completed diagnostic
    /// second's timings and the live pool's presenter facts.
    pub(crate) fn emit_stats(&self) {
        let stats = stats_snapshot(
            self.stats,
            self.timings,
            self.generation
                .as_ref()
                .map(super::generation::DeviceGeneration::live_facts),
        );
        (self.event_sink)(RenderEvent::Stats(stats));
    }

    /// Delivers completed frames of the current generation and returns the
    /// restart cause when a frame completion failed.
    ///
    /// A platform whose presenter only reads frames back (Linux's GTK
    /// path) builds its readback pool here too, so this function is total
    /// on every native target; the `allow` keeps any build without a
    /// target pool covered.
    #[cfg_attr(
        not(any(
            target_vendor = "apple",
            target_os = "windows",
            target_os = "linux",
            feature = "readback-frames",
            test
        )),
        allow(unreachable_code, unused_variables)
    )]
    pub(crate) fn collect_completed(&mut self) -> Option<RenderError> {
        // Stage 2: completions name a host flight, not a worker-pool slot.
        if self
            .generation
            .as_ref()
            .is_some_and(|generation| matches!(generation.pool, PresentationPool::Host(_)))
        {
            return self.collect_host_completed();
        }
        let generation = self.generation.as_mut()?;
        let mut cause = None;
        while let Ok((index, callback_at, result)) = generation.completed.try_recv() {
            let collected_at = Instant::now();
            // The stats facts for this completion, computed with its slot
            // still counted in flight: this one snapshot is the frame's
            // authoritative report (the submit-time snapshot is gone, so a
            // presented frame emits exactly once).
            let live = generation.live_facts();
            // The handle commits `index` only if the presenter confirms it
            // actually took this frame; a delivery a newer one supersedes
            // never advances the slot the layer shows.
            let PresentationPool::Owned(pool) = &mut generation.pool else {
                continue;
            };
            #[cfg(any(target_vendor = "apple", target_os = "linux"))]
            let commit = pool.commit_handle();
            let Some(slot) = pool.slots.get_mut(index) else {
                continue;
            };
            slot.in_flight = false;
            #[cfg(target_os = "linux")]
            let direct_presented = slot.direct_presented;
            #[cfg(target_os = "linux")]
            {
                slot.direct_presented = false;
            }
            let submitted_at = slot.submitted_at;
            if let Some(submitted_at) = submitted_at {
                self.pacing
                    .submit_to_callback
                    .record(callback_at.saturating_duration_since(submitted_at));
                self.pacing
                    .callback_to_collect
                    .record(collected_at.saturating_duration_since(callback_at));
            }
            match result {
                Ok(()) => {
                    #[cfg(target_os = "linux")]
                    if self.control.dmabuf_unsupported()
                        && matches!(slot.backing, TargetBacking::DmaBuf { .. })
                    {
                        // The presenter rejected DMA-BUF frames; do not
                        // deliver a completion of the pool that is about to
                        // be rebuilt as CPU readback.
                        continue;
                    }
                    #[cfg(target_os = "linux")]
                    if direct_presented {
                        // The frame was already handed to the presenter with
                        // its explicit sync fd at submission. The completion
                        // only marks the GPU work done and reports the one
                        // authoritative stats snapshot.
                        self.stats.displayed += 1;
                        (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                            self.stats,
                            self.timings,
                            Some(live),
                        )));
                        continue;
                    }
                    // An Apple surface or a Linux DMA-BUF stays held until
                    // the host's delivery drops: the presenter may hop the
                    // frame to the main queue, and the worker must not render
                    // into the same surface before the layer took it.
                    #[cfg(target_vendor = "apple")]
                    let hold = matches!(slot.backing, TargetBacking::IoSurface { .. })
                        .then(|| slot.hold());
                    #[cfg(target_os = "linux")]
                    let hold =
                        matches!(slot.backing, TargetBacking::DmaBuf { .. }).then(|| slot.hold());
                    // Build this completion's frame from its backing, then
                    // deliver it on the one path all presenters share.
                    let frame = match &slot.backing {
                        #[allow(unused_variables)] // the arms below are cfg-gated
                        TargetBacking::Readback {
                            buffer,
                            padded_bytes_per_row,
                        } => {
                            #[cfg(not(any(
                                target_os = "linux",
                                feature = "readback-frames",
                                test
                            )))]
                            {
                                // No readback pool exists in this build: the
                                // presenter has no CPU-pixel frame to show,
                                // and a target that cannot export is an error
                                // (reported where the pool is built).
                                unreachable!(
                                    "a readback target cannot reach the presenter without \
                                     the readback-frames feature"
                                )
                            }
                            #[cfg(any(target_os = "linux", feature = "readback-frames", test))]
                            {
                                let format = generation.cx.target_format();
                                let texel = format.block_copy_size(None).unwrap_or(4).max(1);
                                let frame_size = slot.size;
                                let tight = (frame_size.width * texel) as usize;
                                let padded = *padded_bytes_per_row as usize;
                                // A concurrent device loss can destroy the readback
                                // buffer between its map callback and this read;
                                // reading or unmapping a destroyed buffer panics
                                // inside wgpu. Turn that into a restart instead of
                                // crashing the worker thread.
                                let read =
                                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                        let mut pixels = vec![
                                            0_u8;
                                            (frame_size.width * frame_size.height * texel)
                                                as usize
                                        ];
                                        {
                                            let mapped = buffer.slice(..).get_mapped_range();
                                            for (row, target) in
                                                pixels.chunks_exact_mut(tight).enumerate()
                                            {
                                                let start = row * padded;
                                                target
                                                    .copy_from_slice(&mapped[start..start + tight]);
                                            }
                                        }
                                        buffer.unmap();
                                        pixels
                                    }));
                                let Ok(mut pixels) = read else {
                                    if cause.is_none() {
                                        cause = Some(RenderError::new(
                                            codes::DEVICE_LOST,
                                            "frame readback buffer was destroyed before it was read",
                                        ));
                                    }
                                    continue;
                                };
                                if format == wgpu::TextureFormat::Bgra8Unorm {
                                    for pixel in pixels.as_chunks_mut::<4>().0 {
                                        pixel.swap(0, 2);
                                    }
                                }
                                Frame::Readback(RenderFrame::new(pixels, frame_size))
                            }
                        }
                        #[cfg(target_vendor = "apple")]
                        TargetBacking::IoSurface { surface } => {
                            // SAFETY: the pool's slot owns a retained surface,
                            // the `hold` above keeps that slot out of reuse
                            // until the delivery drops, and the macOS host
                            // retains the surface again before queuing the
                            // delivery — so it outlives even a pool rebuild.
                            let ptr = std::ptr::NonNull::new(surface.as_ref()
                                as *const objc2_io_surface::IOSurfaceRef
                                as *mut std::ffi::c_void)
                            .expect("an IOSurface pointer is never null");
                            Frame::Surface(unsafe { SharedSurface::from_raw(ptr, slot.size) })
                        }
                        #[cfg(target_os = "linux")]
                        TargetBacking::DmaBuf { export, .. } => {
                            let capabilities = generation.cx.capabilities();
                            match export.frame(
                                slot.size,
                                capabilities.color_space,
                                capabilities.alpha,
                            ) {
                                Ok(frame) => Frame::DmaBuf(frame),
                                Err(error) => {
                                    if cause.is_none() {
                                        cause = Some(error);
                                    }
                                    continue;
                                }
                            }
                        }
                        #[cfg(target_os = "windows")]
                        TargetBacking::SharedTexture {
                            pool, slot: shared, ..
                        } => Frame::Shared(SharedFrame {
                            pool: pool.clone(),
                            uploaded: false,
                            slot: *shared,
                            value: pool.slot_value(*shared),
                            size: slot.size,
                        }),
                    };
                    // A readback frame reaches the presenter as CPU pixels,
                    // so its slot is free at once; a zero-copy frame keeps
                    // the slot until the display side releases it.
                    let retains_slot = !matches!(slot.backing, TargetBacking::Readback { .. });
                    // The pool's slot rules already bounded production to
                    // what the presenter released, so the frame presents
                    // without drawing an outlet credit; the delivery's
                    // lease still reports the host's hold. The outlet stamps
                    // the serial; the generation is the one the recovery
                    // path last reported.
                    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
                    if let Some(hold) = hold {
                        // The slot is reclaimed exactly when the host drops
                        // the delivery, never when `present` merely queued
                        // it for the main thread. The commit runs only when
                        // the layer actually took the frame.
                        self.outlet.present_with_hooks(
                            frame,
                            move || drop(hold),
                            move || {
                                commit.store(index + 1, Ordering::Release);
                            },
                        );
                    } else {
                        self.outlet.present(frame);
                    }
                    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
                    self.outlet.present(frame);
                    let presented_at = Instant::now();
                    if let Some(submitted_at) = submitted_at {
                        self.pacing
                            .present
                            .record(presented_at.saturating_duration_since(submitted_at));
                    }
                    self.pacing
                        .collect_to_present
                        .record(presented_at.saturating_duration_since(collected_at));
                    if retains_slot {
                        slot.presented_at = Some(presented_at);
                    }
                    self.stats.displayed += 1;
                    (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                        self.stats,
                        self.timings,
                        Some(live),
                    )));
                }
                Err(error) => {
                    // No buffer.unmap() here: a failed completion means the
                    // device is gone and may already have destroyed the
                    // buffer — unmapping a destroyed buffer is a fatal
                    // validation error on D3D12. The restart below drops the
                    // whole generation, slots and buffers included.
                    if cause.is_none() {
                        cause = Some(RenderError::new(
                            codes::DEVICE_LOST,
                            format!("frame completion failed: {error}"),
                        ));
                    } else {
                        log::warn!(
                            "another frame completion failed during the same restart: {error}"
                        );
                    }
                }
            }
        }
        cause
    }

    /// Collects completed host-owned frames, submits their leases back to
    /// the host and emits the authoritative stats snapshot of each. Returns
    /// the restart cause when a submit or the GPU work failed.
    ///
    /// The completion's snapshot is taken with the frame still counted in
    /// flight, matching the worker-pool path: one presented frame reports
    /// exactly once, with the pool occupancy it observed.
    fn collect_host_completed(&mut self) -> Option<RenderError> {
        let mut cause = None;
        loop {
            let completion =
                self.generation
                    .as_ref()
                    .and_then(|generation| match &generation.pool {
                        PresentationPool::Host(host) => host.try_completed(),
                        PresentationPool::Owned(_) => None,
                    });
            let Some((flight_id, callback_at, result)) = completion else {
                break;
            };
            let collected_at = Instant::now();
            let Some(generation) = self.generation.as_mut() else {
                break;
            };
            let live = generation.live_facts();
            let source_generation = generation.cx.generation;
            let frame = match &mut generation.pool {
                PresentationPool::Host(host) => host.take(flight_id),
                PresentationPool::Owned(_) => None,
            };
            let Some(frame) = frame else {
                continue;
            };
            self.pacing
                .submit_to_callback
                .record(callback_at.saturating_duration_since(frame.submitted_at));
            self.pacing
                .callback_to_collect
                .record(collected_at.saturating_duration_since(callback_at));
            match result {
                Ok(()) => {
                    if let Err(error) = frame
                        .target
                        .submit(TargetCompletion::ready(source_generation))
                    {
                        // The host rejected the frame after it was rendered:
                        // report it as the restart cause rather than
                        // panicking. The lease was consumed either way.
                        if cause.is_none() {
                            cause = Some(error);
                        }
                        continue;
                    }
                    // The host took the frame: report the whole submission
                    // span and the main-thread hop, exactly as the worker-pool
                    // path does.
                    let presented_at = Instant::now();
                    self.pacing
                        .present
                        .record(presented_at.saturating_duration_since(frame.submitted_at));
                    self.pacing
                        .collect_to_present
                        .record(presented_at.saturating_duration_since(collected_at));
                    self.stats.displayed += 1;
                    (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                        self.stats,
                        self.timings,
                        Some(live),
                    )));
                }
                Err(error) => {
                    if cause.is_none() {
                        cause = Some(RenderError::new(
                            codes::DEVICE_LOST,
                            format!("host target completion failed: {error}"),
                        ));
                    } else {
                        log::warn!(
                            "another host target completion failed during the same restart: \
                             {error}"
                        );
                    }
                }
            }
        }
        cause
    }

    /// Renders and submits one frame for the tick at `now` (queued at
    /// `queued_at`), and returns the restart cause when the scene's `render`
    /// failed. A tick produces
    /// nothing — counted in the statistics — while the viewport is
    /// invisible or zero-sized (`skipped_invisible`), while the frame-rate
    /// cap holds a render back (`skipped_capped`), and while every target
    /// slot is still in flight (`skipped_busy`). A tick with nothing to
    /// draw (on-demand and clean) passes quietly.
    pub(crate) fn render_on_tick(&mut self, now: f64, queued_at: Instant) -> Option<RenderError> {
        // Stage 2: a host-owned pool replaces the worker's own presentation
        // slots, so the frame is acquired and submitted through it instead.
        if self
            .generation
            .as_ref()
            .is_some_and(|generation| matches!(generation.pool, PresentationPool::Host(_)))
        {
            return self.render_host_frame(now, queued_at);
        }
        let generation = self.generation.as_mut()?;
        // One extent for the whole frame. The host resizes from another
        // thread at any time, and the pool, the scene's depth buffer and
        // every copy recorded below must agree: reading the live size again
        // mid-frame can attach a depth buffer of one extent to a colour
        // target of another and fail validation.
        let size = self.control.size();
        if !self.control.visible() || size.is_empty() {
            self.stats.skipped_invisible += 1;
            return None;
        }
        let max_size = generation.cx.capabilities().max_size;
        if size.width > max_size || size.height > max_size {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                codes::QUOTA_EXCEEDED,
                format!(
                    "render target {}x{} exceeds the configured quota",
                    size.width, size.height
                ),
            )));
            // Nothing renders at this extent, so no busy retry is owed: a
            // deferred flag would keep the completion poll spinning.
            self.schedule.busy_deferred = false;
            self.schedule.dirty = false;
            return None;
        }
        let PresentationPool::Owned(pool) = &generation.pool else {
            return None;
        };
        let rebuild = !size.is_empty() && pool.size() != size;
        let rebuild_blocked = rebuild && pool.any_in_flight();
        if rebuild_blocked {
            // The old extent's frames still hold their slots, so the pool
            // cannot be rebuilt this turn — and drawing into the old slots
            // at the new extent would attach a depth buffer of one size to a
            // colour target of another. Keep the tick owed: the completion
            // poll retries it once a slot frees.
            self.stats.skipped_busy += 1;
            self.schedule.busy_deferred = true;
            self.schedule.dirty = true;
            return None;
        }
        if rebuild {
            let capabilities = generation.cx.capabilities();
            #[cfg(target_os = "linux")]
            let dmabuf_modifiers = generation.cx.dmabuf_modifiers(capabilities.format);
            #[cfg(not(target_os = "linux"))]
            let dmabuf_modifiers: Vec<u64> = Vec::new();
            let built = TargetPool::build_with_dmabuf(
                &generation.cx.device,
                size,
                &capabilities,
                self.presenter.allow_shared(),
                self.options.slots,
                !self.control.dmabuf_unsupported(),
                &dmabuf_modifiers,
            );
            match built {
                Ok(pool) => generation.pool = PresentationPool::Owned(pool),
                Err(error) => {
                    // A native presenter has no readback fallback: report
                    // the unavailable zero-copy target and restart.
                    (self.event_sink)(RenderEvent::Error(error.clone()));
                    return Some(error);
                }
            }
            self.schedule.dirty = true;
        }

        // The host rejected DMA-BUF frames: do not submit more of them
        // while the fallback rebuild drains the in-flight ones.
        #[cfg(target_os = "linux")]
        if self.control.dmabuf_unsupported()
            && let PresentationPool::Owned(pool) = &generation.pool
            && matches!(pool.plan(), crate::present::PoolPlan::DmaBuf)
        {
            self.schedule.busy_deferred = false;
            return None;
        }

        if !(self.schedule.dirty || self.control.continuous()) {
            return None;
        }
        // `self.control.frame_rate()`/`self.options` are read as fields: `generation`
        // borrows `self.generation` mutably for the rest of this method.
        let cap = self.control.frame_rate().or(self.options.frame_rate);
        if let Some(cap) = cap {
            let due = self
                .schedule
                .last_render_now
                .is_none_or(|last| now + 0.0001 >= last + 1.0 / f64::from(cap));
            if !due {
                self.stats.skipped_capped += 1;
                // The cap, not a busy slot, held the frame back: the owed
                // retry is settled and the next tick decides afresh. Keep
                // `dirty` so that tick draws the frame.
                self.schedule.busy_deferred = false;
                return None;
            }
        }
        self.pacing.tick_to_render.record(queued_at.elapsed());
        let PresentationPool::Owned(pool) = &mut generation.pool else {
            return None;
        };
        let shown = pool.committed_slot();
        let Some(index) = pool.free_slot(shown) else {
            self.stats.skipped_busy += 1;
            for (index, slot) in pool.slots.iter().enumerate() {
                if slot.in_flight {
                    self.pacing.busy_in_flight += 1;
                } else if shown == Some(index) {
                    self.pacing.busy_shown += 1;
                } else {
                    self.pacing.busy_in_use += 1;
                }
            }
            // The tick's frame is owed: retry on the completion poll's
            // cadence, so a slot freed mid-vsync is picked up at once
            // instead of idling until the next tick.
            self.schedule.busy_deferred = true;
            self.schedule.dirty = true;
            return None;
        };
        #[cfg(target_os = "linux")]
        let commit = pool.commit_handle();
        let slot = &mut pool.slots[index];
        #[cfg(target_os = "linux")]
        let (dma_buf_image, dma_buf_reuse) = match &slot.backing {
            TargetBacking::DmaBuf { released, .. } => (dma_buf_image(&slot.texture), *released),
            _ => (None, false),
        };
        // The GPU must not overwrite a texture the host still shows. The
        // selection above already ruled that out on the CPU side; the queue
        // wait states it for the frame itself, and is already satisfied
        // whenever the slot passed `slot_free`.
        #[cfg(target_os = "windows")]
        if let TargetBacking::SharedTexture {
            pool, slot: shared, ..
        } = &slot.backing
            && let Err(error) = pool.wait_consumed(*shared)
        {
            log::warn!(
                "render worker of domain {}: cannot wait for the host's frame: {error}",
                self.domain.id()
            );
        }
        // The slot's previous frame left the pool: how long the display
        // side held it (present → reusable) is the retention the pool
        // actually waits on, and completing the slot's cycle
        // (submit → reusable) is what throttles it.
        if let Some(presented_at) = slot.presented_at {
            self.pacing.present_to_free.record(presented_at.elapsed());
        }
        if let Some(submitted_at) = slot.submitted_at {
            self.pacing.cycle.record(submitted_at.elapsed());
        }
        self.serial += 1;
        let serial = self.serial;
        // The raw Vulkan barriers cannot share a command encoder with the
        // wgpu-encoded scene work (wgpu forbids mixing the two encoding
        // APIs), so each is its own raw-only command buffer submitted around
        // the frame.
        #[cfg(target_os = "linux")]
        let acquire_cmd = if dma_buf_reuse && let Some(image) = dma_buf_image {
            let mut acquire =
                generation
                    .cx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nsh-render DMA-BUF acquire"),
                    });
            crate::present::dmabuf::record_barrier(
                &generation.cx.device,
                &mut acquire,
                image,
                false,
            );
            Some(acquire.finish())
        } else {
            None
        };
        let mut encoder =
            generation
                .cx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nsh-render frame"),
                });
        // GPU frame timing brackets the scene's work; a profiler without the
        // adapter's timestamp features is inert.
        generation.profiler.begin_frame(&mut encoder, index);
        // A multisampled granted target renders into the slot's colour
        // attachment and resolves into the presentable view; at one sample
        // the presentable view is the attachment and nothing resolves.
        let (view, resolve_target, sample_count) = match &slot.msaa {
            Some(msaa) => (&msaa.view, Some(&slot.view), msaa.sample_count),
            None => (&slot.view, None, 1),
        };
        let encode_at = Instant::now();
        {
            // The target borrows the encoder and the generation's readback
            // service for exactly the scene's recording; the block ends the
            // borrow before the frame's end timestamp is written.
            let mut target = WgpuTarget {
                view,
                resolve_target,
                encoder: &mut encoder,
                size,
                format: generation.cx.target_format(),
                sample_count,
                serial,
                now: Instant::now(),
                readback: &mut generation.readback,
                profiler: &mut generation.profiler,
                profile_slot: index,
                generation: generation.cx.generation,
                events: &self.event_sink,
            };
            if let Err(error) = self.scene.render(&generation.cx, &mut target) {
                return Some(error);
            }
        }
        generation.profiler.end_frame(&mut encoder, index);
        // A target where readback is the only backing makes this pattern
        // irrefutable; the Apple and Windows targets add the others.
        #[allow(irrefutable_let_patterns)]
        if let TargetBacking::Readback {
            buffer,
            padded_bytes_per_row,
        } = &slot.backing
        {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(*padded_bytes_per_row),
                        rows_per_image: Some(size.height),
                    },
                },
                wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        #[cfg(target_os = "windows")]
        if let TargetBacking::SharedTexture {
            copy_target: Some(shared),
            ..
        } = &slot.backing
        {
            // The driver refused a shareable render target: the frame was
            // rendered privately and is copied into the shared texture in the
            // same submission.
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &slot.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: shared,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        // The scene may not have touched the target (a no-op render), so
        // state the surface's expected layout explicitly for wgpu before the
        // raw release barrier runs on the next command buffer.
        #[cfg(target_os = "linux")]
        if matches!(slot.backing, TargetBacking::DmaBuf { .. }) {
            encoder.transition_resources(
                std::iter::empty(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &slot.texture,
                    selector: None,
                    state: wgpu::TextureUses::COLOR_TARGET,
                }),
            );
        }
        let finished = encoder.finish();
        #[cfg(target_os = "linux")]
        let release_cmd = if let Some(image) = dma_buf_image {
            let mut release =
                generation
                    .cx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nsh-render DMA-BUF release"),
                    });
            crate::present::dmabuf::record_barrier(
                &generation.cx.device,
                &mut release,
                image,
                true,
            );
            Some(release.finish())
        } else {
            None
        };
        self.pacing.encode.record(encode_at.elapsed());
        // The device can be lost (or replaced) while the scene records. Do
        // not submit into it or register maps on its buffers: the restart
        // owns the next turn, and the pending readbacks die with the
        // generation they belong to.
        if self.domain.device_lost_since(generation.cx.generation)
            || self.domain.current_generation() != generation.cx.generation
        {
            return Some(RenderError::new(
                codes::DEVICE_LOST,
                "the device was lost while a frame was recording",
            ));
        }
        #[cfg(target_os = "linux")]
        let mut pending_semaphore: Option<(
            std::sync::Arc<crate::present::dmabuf::SemaphoreReaper>,
            u64,
            ash::vk::Semaphore,
        )> = None;
        #[cfg(target_os = "linux")]
        let mut semaphore_submitted = false;
        #[cfg(target_os = "linux")]
        let mut submitted = false;
        #[cfg(target_os = "linux")]
        {
            let mut commands = Vec::with_capacity(3);
            if let Some(acquire) = acquire_cmd {
                commands.push(acquire);
            }
            commands.push(finished);
            if let Some(release) = release_cmd {
                commands.push(release);
            }
            let mut commands = Some(commands);
            if dma_buf_image.is_some()
                && let Some(reaper) = generation.semaphore_reaper.clone()
                && let Some(semaphore) =
                    crate::present::dmabuf::create_export_semaphore(&generation.cx.device)
            {
                let semaphore_id = reaper.hold(semaphore);
                let accepted = {
                    let _guard = generation
                        .cx
                        .submit_lock
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let scopes = SubmitScopes::push(&generation.cx.device);
                    let accepted = crate::present::dmabuf::add_queue_signal_semaphore(
                        &generation.cx.queue,
                        semaphore,
                    );
                    if accepted && let Some(commands) = commands.take() {
                        let index = generation.cx.queue.submit(commands);
                        submitted = submission_accepted(&generation.cx.device, index, scopes);
                        if submitted {
                            pending_semaphore = Some((reaper.clone(), semaphore_id, semaphore));
                        } else {
                            // Flush the queued signal semaphore with an empty
                            // submit so Vulkan legitimately signals it; the
                            // completion callback releases it. No sync fd is
                            // exported from a rejected frame.
                            let flush_scopes = SubmitScopes::push(&generation.cx.device);
                            let flush_index = generation.cx.queue.submit(Vec::new());
                            if submission_accepted(&generation.cx.device, flush_index, flush_scopes)
                            {
                                let release_reaper = reaper.clone();
                                generation.cx.queue.on_submitted_work_done(move || {
                                    release_reaper.release(semaphore_id);
                                });
                            }
                            // A lost or still-failing device keeps the
                            // semaphore in `reaper` until
                            // `DeviceGeneration::drop`.
                        }
                    } else {
                        let _ = scopes.pop_ok();
                    }
                    accepted
                };
                if !accepted {
                    reaper.release(semaphore_id);
                } else if submitted {
                    semaphore_submitted = true;
                }
            }
            if let Some(commands) = commands.take() {
                let _guard = generation
                    .cx
                    .submit_lock
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                submitted = submit_checked(&generation.cx.device, &generation.cx.queue, commands);
            }
            if submitted && let TargetBacking::DmaBuf { released, .. } = &mut slot.backing {
                *released = true;
            }
        }
        #[cfg(not(target_os = "linux"))]
        generation.cx.queue.submit([finished]);
        // The frame is on the queue: the readback copies it carries can be
        // mapped now (wgpu refuses to submit a command buffer that uses a
        // buffer with a pending map). A completed map wakes this worker.
        generation.readback.submit(self.wake.clone());
        generation.profiler.submit(&self.wake);
        // The frame's fence value follows its submission on the same queue,
        // so a presenter that waits on it sees the frame's writes.
        #[cfg(target_os = "windows")]
        if let TargetBacking::SharedTexture {
            pool, slot: shared, ..
        } = &slot.backing
        {
            let value = pool.next_value();
            pool.set_slot_value(*shared, value);
            if let Err(error) = pool.signal_produced(value) {
                return Some(RenderError::new(
                    codes::DEVICE_LOST,
                    format!("cannot signal the shared frame's fence: {error}"),
                ));
            }
        }
        slot.in_flight = true;
        slot.submitted_at = Some(Instant::now());
        slot.presented_at = None;
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.schedule.busy_deferred = false;
        self.schedule.last_render_now = Some(now);
        self.schedule.rate_frames += 1;
        if self.schedule.rate_start.is_none() {
            self.schedule.rate_start = Some(now);
        }
        self.schedule.dirty = false;
        // Linux explicit sync: when the submitted semaphore exported a
        // SYNC_FD, hand the frame to the presenter immediately with that
        // fence attached; the completion callback below still runs to
        // release the semaphore and clear `in_flight` before slot reuse.
        // An already-signalled semaphore (fd == -1) means the GPU work is
        // done, so the frame presents ready without a sync fd.
        #[cfg(target_os = "linux")]
        if semaphore_submitted && let Some((_, _, semaphore)) = &pending_semaphore {
            use crate::present::dmabuf::SyncFdExport;
            let sync_fd =
                match crate::present::dmabuf::export_sync_fd(&generation.cx.device, *semaphore) {
                    SyncFdExport::Fd(fd) => Some(Some(fd)),
                    SyncFdExport::AlreadySignaled => Some(None),
                    SyncFdExport::Failed => {
                        log::debug!(
                            "render worker of domain {}: SYNC_FD export failed; presenting after \
                         GPU completion without explicit sync",
                            self.domain.id()
                        );
                        None
                    }
                };
            if let Some(sync_fd) = sync_fd
                && let TargetBacking::DmaBuf { export, .. } = &slot.backing
            {
                let capabilities = generation.cx.capabilities();
                match export.frame(slot.size, capabilities.color_space, capabilities.alpha) {
                    Ok(frame) => {
                        let frame = match sync_fd {
                            Some(fd) => frame.with_sync_fd(fd),
                            None => frame,
                        };
                        let held = slot.hold();
                        let presented_at = Instant::now();
                        self.outlet
                            .present_with_hooks(Frame::DmaBuf(frame), move || drop(held), {
                                let commit = commit.clone();
                                move || {
                                    commit.store(index + 1, Ordering::Release);
                                }
                            });
                        if let Some(submitted_at) = slot.submitted_at {
                            self.pacing
                                .present
                                .record(presented_at.saturating_duration_since(submitted_at));
                        }
                        slot.presented_at = Some(presented_at);
                        slot.direct_presented = true;
                    }
                    Err(error) => {
                        log::warn!(
                            "render worker of domain {}: cannot build the sync DMA-BUF frame: \
                             {error}",
                            self.domain.id()
                        );
                    }
                }
            }
        }
        let mapped = generation.completed_tx.clone();
        let wake = self.wake.clone();
        match &slot.backing {
            TargetBacking::Readback { buffer, .. } => {
                // The same loss race as the texel maps: a destroyed buffer
                // makes `map_async` panic. The restart drops the slot and
                // the generation, so a failure here is only logged.
                let registered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    buffer
                        .slice(..)
                        .map_async(wgpu::MapMode::Read, move |result| {
                            let _ = mapped.send((
                                index,
                                Instant::now(),
                                result.map_err(|error| error.to_string()),
                            ));
                            let _ = wake.try_send(super::WorkerMessage::Wake);
                        });
                }));
                if registered.is_err() {
                    log::warn!(
                        "dropping frame {serial}'s completion map: its device was lost before \
                         the map was registered"
                    );
                }
            }
            #[cfg(target_vendor = "apple")]
            TargetBacking::IoSurface { .. } => {
                let wake = wake.clone();
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, Instant::now(), Ok(())));
                    let _ = wake.try_send(super::WorkerMessage::Wake);
                });
            }
            #[cfg(target_os = "linux")]
            TargetBacking::DmaBuf { .. } => {
                let wake = wake.clone();
                let pending = pending_semaphore;
                generation.cx.queue.on_submitted_work_done(move || {
                    if let Some((reaper, semaphore_id, _semaphore)) = pending {
                        reaper.release(semaphore_id);
                    }
                    let _ = mapped.send((index, Instant::now(), Ok(())));
                    let _ = wake.try_send(super::WorkerMessage::Wake);
                });
            }
            #[cfg(target_os = "windows")]
            TargetBacking::SharedTexture { .. } => {
                let wake = wake.clone();
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, Instant::now(), Ok(())));
                    let _ = wake.try_send(super::WorkerMessage::Wake);
                });
            }
        }
        // The frame is handed off: destroy the device at the diagnostic
        // frame, matching stage 2's post-handoff ordering.
        if !self.diagnostics.forced_loss_fired
            && self.diagnostics.force_device_lost_at == Some(serial)
        {
            self.diagnostics.forced_loss_fired = true;
            log::warn!("NSH_RENDER_FORCE_DEVICE_LOST: destroying the device at frame {serial}");
            generation.cx.device.destroy();
        }
        // No submit-time stats: the presented frame's completion emits the
        // one authoritative snapshot, so a host serializes `frameStats`
        // once per displayed frame instead of three times.
        None
    }

    /// Renders and submits one frame into a host-owned target (stage 2).
    ///
    /// The host's description — not the viewport's requested size — is the
    /// authority for the extent, format and sample count. An exhausted pool
    /// leaves the tick owed (`busy_deferred`), so the completion poll
    /// retries as soon as the host frees a slot. The submission registers a
    /// completion callback exactly like the worker-pool path; the lease is
    /// returned to the host when the completion is collected.
    fn render_host_frame(&mut self, now: f64, queued_at: Instant) -> Option<RenderError> {
        #[cfg(target_os = "linux")]
        if self.control.dmabuf_unsupported() {
            self.schedule.busy_deferred = false;
            return None;
        }
        let size = self.control.size();
        if !self.control.visible() || size.is_empty() {
            self.stats.skipped_invisible += 1;
            return None;
        }
        let (description, sample_count) = {
            let generation = self.generation.as_ref()?;
            let PresentationPool::Host(host) = &generation.pool else {
                return None;
            };
            // The host surface is always single-sampled; the render pass
            // follows the worker's negotiated grant, resolving into the
            // imported surface when multisampled.
            (
                host.description(),
                generation.cx.capabilities().sample_count.max(1),
            )
        };
        if description.size.is_empty() {
            self.stats.skipped_invisible += 1;
            return None;
        }
        let max_size = self
            .generation
            .as_ref()
            .map_or(u32::MAX, |generation| generation.cx.capabilities().max_size);
        if description.size.width > max_size || description.size.height > max_size {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                codes::QUOTA_EXCEEDED,
                format!(
                    "render target {}x{} exceeds the configured quota",
                    description.size.width, description.size.height
                ),
            )));
            // Nothing renders at this extent, so no busy retry is owed: a
            // deferred flag would keep the completion poll spinning.
            self.schedule.busy_deferred = false;
            self.schedule.dirty = false;
            return None;
        }
        if !(self.schedule.dirty || self.control.continuous()) {
            return None;
        }
        let cap = self.control.frame_rate().or(self.options.frame_rate);
        if let Some(cap) = cap {
            let due = self
                .schedule
                .last_render_now
                .is_none_or(|last| now + 0.0001 >= last + 1.0 / f64::from(cap));
            if !due {
                self.stats.skipped_capped += 1;
                self.schedule.busy_deferred = false;
                return None;
            }
        }
        self.pacing.tick_to_render.record(queued_at.elapsed());
        let outcome = {
            let generation = self.generation.as_mut()?;
            let PresentationPool::Host(host) = &mut generation.pool else {
                return None;
            };
            host.acquire_and_import(&generation.cx.device, sample_count)
        };
        let frame = match outcome {
            AcquireOutcome::Ready(frame) => *frame,
            AcquireOutcome::Busy => {
                self.stats.skipped_busy += 1;
                // The tick's frame is owed: retry on the completion poll's
                // cadence, so a host slot freed mid-vsync is picked up at
                // once instead of idling until the next tick.
                self.schedule.busy_deferred = true;
                self.schedule.dirty = true;
                return None;
            }
            AcquireOutcome::Empty => {
                self.stats.skipped_invisible += 1;
                self.schedule.busy_deferred = false;
                return None;
            }
            AcquireOutcome::Unsupported => {
                self.schedule.busy_deferred = false;
                self.schedule.dirty = false;
                if !self.host_unsupported_reported {
                    self.host_unsupported_reported = true;
                    (self.event_sink)(RenderEvent::Error(RenderError::new(
                        codes::FEATURE_UNAVAILABLE,
                        "this backend cannot render into the host's target handle",
                    )));
                }
                return None;
            }
        };
        let size = frame.size;
        let generation = self.generation.as_mut()?;
        #[cfg(target_os = "linux")]
        let host_image = dma_buf_image(&frame.texture);
        #[cfg(target_os = "linux")]
        let host_acquire = if frame.released.load(Ordering::Acquire)
            && let Some(image) = host_image
        {
            let mut acquire =
                generation
                    .cx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nsh-render host DMA-BUF acquire"),
                    });
            crate::present::dmabuf::record_barrier(
                &generation.cx.device,
                &mut acquire,
                image,
                false,
            );
            Some(acquire.finish())
        } else {
            None
        };
        self.serial += 1;
        let serial = self.serial;
        let mut encoder =
            generation
                .cx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nsh-render host frame"),
                });
        generation
            .profiler
            .begin_frame(&mut encoder, frame.slot_index);
        let encode_at = Instant::now();
        {
            let mut target = WgpuTarget {
                view: &frame.attachment,
                resolve_target: frame.resolve_target.as_ref(),
                encoder: &mut encoder,
                size,
                format: frame.format,
                sample_count: frame.sample_count,
                serial,
                now: Instant::now(),
                readback: &mut generation.readback,
                profiler: &mut generation.profiler,
                profile_slot: frame.slot_index,
                generation: generation.cx.generation,
                events: &self.event_sink,
            };
            if let Err(error) = self.scene.render(&generation.cx, &mut target) {
                // Dropping `frame` releases its lease back to the host.
                return Some(error);
            }
        }
        generation
            .profiler
            .end_frame(&mut encoder, frame.slot_index);
        // Windows: a driver that did not expose the host's resource as a
        // render target was rendered privately. Copy the frame into the
        // host's shared texture in the same submission.
        #[cfg(target_os = "windows")]
        if let Some(copy_target) = &frame.copy_target {
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &frame.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: copy_target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: size.width,
                    height: size.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        #[cfg(target_os = "linux")]
        if host_image.is_some() {
            // The scene may not have touched the target; state the imported
            // texture's expected layout for wgpu before the raw release
            // barrier runs in its own command buffer.
            encoder.transition_resources(
                std::iter::empty(),
                std::iter::once(wgpu::TextureTransition {
                    texture: &frame.texture,
                    selector: None,
                    state: wgpu::TextureUses::COLOR_TARGET,
                }),
            );
        }
        let finished = encoder.finish();
        #[cfg(target_os = "linux")]
        let host_release = if let Some(image) = host_image {
            let mut release =
                generation
                    .cx
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nsh-render host DMA-BUF release"),
                    });
            crate::present::dmabuf::record_barrier(
                &generation.cx.device,
                &mut release,
                image,
                true,
            );
            Some(release.finish())
        } else {
            None
        };
        self.pacing.encode.record(encode_at.elapsed());
        // The device can be lost (or replaced) while the scene records. Do
        // not submit into it: the restart owns the next turn and dropping
        // the frame returns its slot to the host unused.
        if self.domain.device_lost_since(generation.cx.generation)
            || self.domain.current_generation() != generation.cx.generation
        {
            return Some(RenderError::new(
                codes::DEVICE_LOST,
                "the device was lost while a host-owned frame was recording",
            ));
        }
        // Windows hands the lease back on this turn (there is no completion
        // round-trip), so presentation is timed here: submit → fence signal
        // → lease returned. Linux captures the submit timestamp before
        // `queue.submit`, matching the frame's actual submission time.
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        let submitted_at = Instant::now();
        #[cfg(target_os = "linux")]
        let mut host_pending_semaphore: Option<(
            std::sync::Arc<crate::present::dmabuf::SemaphoreReaper>,
            u64,
            ash::vk::Semaphore,
        )> = None;
        #[cfg(target_os = "linux")]
        let mut host_semaphore_submitted = false;
        #[cfg(target_os = "linux")]
        let mut host_submitted = false;
        #[cfg(target_os = "linux")]
        let mut host_sync_export: Option<crate::present::dmabuf::SyncFdExport> = None;
        #[cfg(target_os = "linux")]
        {
            let mut commands = Vec::with_capacity(3);
            if let Some(acquire) = host_acquire {
                commands.push(acquire);
            }
            commands.push(finished);
            if let Some(release) = host_release {
                commands.push(release);
            }
            let mut commands = Some(commands);
            if host_image.is_some()
                && let Some(reaper) = generation.semaphore_reaper.clone()
                && let Some(semaphore) =
                    crate::present::dmabuf::create_export_semaphore(&generation.cx.device)
            {
                let semaphore_id = reaper.hold(semaphore);
                let accepted = {
                    let _guard = generation
                        .cx
                        .submit_lock
                        .lock()
                        .unwrap_or_else(|error| error.into_inner());
                    let scopes = SubmitScopes::push(&generation.cx.device);
                    let accepted = crate::present::dmabuf::add_queue_signal_semaphore(
                        &generation.cx.queue,
                        semaphore,
                    );
                    if accepted && let Some(commands) = commands.take() {
                        let index = generation.cx.queue.submit(commands);
                        host_submitted = submission_accepted(&generation.cx.device, index, scopes);
                        if host_submitted {
                            host_pending_semaphore =
                                Some((reaper.clone(), semaphore_id, semaphore));
                        } else {
                            // Flush the queued signal semaphore with an empty
                            // submit so Vulkan legitimately signals it; the
                            // completion callback releases it. No sync fd is
                            // exported from a rejected frame.
                            let flush_scopes = SubmitScopes::push(&generation.cx.device);
                            let flush_index = generation.cx.queue.submit(Vec::new());
                            if submission_accepted(&generation.cx.device, flush_index, flush_scopes)
                            {
                                let release_reaper = reaper.clone();
                                generation.cx.queue.on_submitted_work_done(move || {
                                    release_reaper.release(semaphore_id);
                                });
                            }
                            // A lost or still-failing device keeps the
                            // semaphore in `reaper` until
                            // `DeviceGeneration::drop`.
                        }
                    } else {
                        let _ = scopes.pop_ok();
                    }
                    accepted
                };
                if !accepted {
                    reaper.release(semaphore_id);
                } else if host_submitted {
                    host_semaphore_submitted = true;
                }
            }
            if let Some(commands) = commands.take() {
                let _guard = generation
                    .cx
                    .submit_lock
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                host_submitted =
                    submit_checked(&generation.cx.device, &generation.cx.queue, commands);
            }
            if host_submitted && host_image.is_some() {
                frame.released.store(true, Ordering::Release);
            }
            if host_semaphore_submitted && let Some((_, _, semaphore)) = &host_pending_semaphore {
                use crate::present::dmabuf::SyncFdExport;
                let exported =
                    crate::present::dmabuf::export_sync_fd(&generation.cx.device, *semaphore);
                if matches!(exported, SyncFdExport::Failed) {
                    log::debug!(
                        "render worker of domain {}: host SYNC_FD export failed; falling back \
                         to completion-based presentation",
                        self.domain.id()
                    );
                }
                host_sync_export = Some(exported);
            }
        }
        #[cfg(not(target_os = "linux"))]
        generation.cx.queue.submit([finished]);
        // The frame is on the queue: the readback copies it carries can be
        // mapped now. A completed map wakes this worker.
        generation.readback.submit(self.wake.clone());
        generation.profiler.submit(&self.wake);
        // Windows: the host waits on the shared `produced` fence itself, on
        // the GPU, so signalling it on this queue is the whole hand-off —
        // the lease goes back at once and no completion round-trip (and no
        // CPU wait) is needed.
        #[cfg(target_os = "windows")]
        {
            let source_generation = generation.cx.generation;
            let value = frame.fence_value;
            let signaled = {
                let produced = &frame.produced;
                // SAFETY: the queue is this generation's live D3D12 queue and
                // the fence was opened on the same device from the host's
                // shared NT handle. A queue signal is GPU-side work: it never
                // blocks the worker thread.
                unsafe { generation.cx.queue.as_hal::<wgpu::hal::api::Dx12>() }
                    .ok_or_else(|| {
                        RenderError::new(
                            codes::DEVICE_LOST,
                            "the queue is not a D3D12 queue; the host's fence cannot be signalled",
                        )
                    })
                    .and_then(|hal| {
                        // SAFETY: a signal on the live queue with the shared
                        // fence opened on this device; GPU-side work.
                        unsafe { hal.as_raw().Signal(produced, value) }.map_err(|error| {
                            RenderError::new(
                                codes::DEVICE_LOST,
                                format!("cannot signal the host frame's fence: {error}"),
                            )
                        })
                    })
            };
            if let Err(error) = signaled {
                return Some(error);
            }
            if let Err(error) = frame
                .target
                .submit(TargetCompletion::fence(source_generation, value))
            {
                return Some(error);
            }
            // The host shows the frame when its GPU reaches `value`; returning
            // the lease is the worker's ground truth that it was handed over.
            self.pacing.present.record(submitted_at.elapsed());
            self.stats.displayed += 1;
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            // Stash the lease under a fresh flight id and wake the worker when
            // the GPU finishes; nothing here blocks on the host.
            let PresentationPool::Host(host) = &mut generation.pool else {
                return None;
            };
            host.submit(&generation.cx.queue, frame, &self.wake);
        }
        #[cfg(target_os = "linux")]
        let mut linux_sync_presented = false;
        #[cfg(target_os = "linux")]
        {
            use crate::present::dmabuf::SyncFdExport;
            let direct_sync = match host_sync_export.take() {
                Some(SyncFdExport::Fd(fd)) => Some(Some(fd)),
                Some(SyncFdExport::AlreadySignaled) => Some(None),
                Some(SyncFdExport::Failed) | None => None,
            };
            let mut frame = Some(frame);
            if let Some(sync_fd) = direct_sync
                && let Some(host_frame) = frame.take()
            {
                let source_generation = generation.cx.generation;
                let HostFrame {
                    target,
                    texture: texture_keepalive,
                    _msaa_texture: msaa_keepalive,
                    ..
                } = host_frame;
                let reaper = host_pending_semaphore
                    .take()
                    .map(|(reaper, semaphore_id, _semaphore)| (reaper, semaphore_id));
                let host_pending = match &generation.pool {
                    PresentationPool::Host(host) => host.pending_sync(),
                    PresentationPool::Owned(_) => return None,
                };
                host_pending.fetch_add(1, Ordering::AcqRel);
                let pending_cb = host_pending.clone();
                let wake = self.wake.clone();
                generation.cx.queue.on_submitted_work_done(move || {
                    if let Some((reaper, semaphore_id)) = reaper {
                        reaper.release(semaphore_id);
                    }
                    drop(texture_keepalive);
                    drop(msaa_keepalive);
                    pending_cb.fetch_sub(1, Ordering::AcqRel);
                    let _ = wake.try_send(super::WorkerMessage::Wake);
                });
                let completion = match sync_fd {
                    Some(sync_fd) => TargetCompletion::sync_fd(source_generation, sync_fd),
                    None => TargetCompletion::ready(source_generation),
                };
                match target.submit(completion) {
                    Ok(()) => {
                        self.pacing.present.record(submitted_at.elapsed());
                        self.stats.displayed += 1;
                        linux_sync_presented = true;
                    }
                    Err(error) => {
                        // The lease was consumed; the keepalive callback
                        // still releases the semaphore and textures when the
                        // GPU work completes.
                        return Some(error);
                    }
                }
            }
            if let Some(frame) = frame {
                if let Some((reaper, semaphore_id, _semaphore)) = host_pending_semaphore.take() {
                    generation.cx.queue.on_submitted_work_done(move || {
                        reaper.release(semaphore_id);
                    });
                }
                let PresentationPool::Host(host) = &mut generation.pool else {
                    return None;
                };
                host.submit(&generation.cx.queue, frame, &self.wake);
            }
        }
        // The bookkeeping every submitted frame shares, whichever platform
        // took the hand-off above.
        self.stats.submitted += 1;
        self.stats.rendered += 1;
        self.schedule.busy_deferred = false;
        self.schedule.last_render_now = Some(now);
        self.schedule.rate_frames += 1;
        if self.schedule.rate_start.is_none() {
            self.schedule.rate_start = Some(now);
        }
        self.schedule.dirty = false;
        if !self.diagnostics.forced_loss_fired
            && self.diagnostics.force_device_lost_at == Some(serial)
        {
            self.diagnostics.forced_loss_fired = true;
            log::warn!("NSH_RENDER_FORCE_DEVICE_LOST: destroying the device at frame {serial}");
            generation.cx.device.destroy();
        }
        // Windows hands the lease back at once, so it emits the submitted
        // frame's one authoritative snapshot here — after the counters above,
        // so the snapshot includes this frame. The non-Windows host emits it
        // when the completion is collected.
        #[cfg(target_os = "windows")]
        self.emit_stats();
        #[cfg(target_os = "linux")]
        if linux_sync_presented {
            self.emit_stats();
        }
        None
    }
}
