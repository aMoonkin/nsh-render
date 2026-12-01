//! Frame rendering and completion delivery.

use std::time::Instant;

#[cfg(any(
    target_vendor = "apple",
    target_os = "windows",
    feature = "readback-frames",
    test
))]
use nsh_render_core::Frame;
#[cfg(any(feature = "readback-frames", test))]
use nsh_render_core::RenderFrame;
#[cfg(target_os = "windows")]
use nsh_render_core::SharedFrame;
#[cfg(target_vendor = "apple")]
use nsh_render_core::SharedSurface;
use nsh_render_core::{RenderError, protocol::codes};

use super::Worker;
use super::generation::stats_snapshot;
use crate::present::{TargetBacking, TargetPool};
use crate::{RenderEvent, WgpuScene, WgpuTarget};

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
    /// A target with no frame representation (Linux, until its presenter
    /// lands) builds no pool — `build_slots` fails there — so the delivery
    /// below never runs; the `allow` covers the code that exists only to
    /// keep this function total on such a build.
    #[cfg_attr(
        not(any(
            target_vendor = "apple",
            target_os = "windows",
            feature = "readback-frames",
            test
        )),
        allow(unreachable_code, unused_variables)
    )]
    pub(crate) fn collect_completed(&mut self) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        let mut cause = None;
        while let Ok((index, callback_at, result)) = generation.completed.try_recv() {
            let collected_at = Instant::now();
            // The stats facts for this completion: computed with its slot
            // still counted in flight, corrected below once it is freed.
            let mut facts = generation.pool.facts();
            let Some(slot) = generation.pool.slots.get_mut(index) else {
                continue;
            };
            slot.in_flight = false;
            facts.pool_in_flight = facts.pool_in_flight.saturating_sub(1);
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
                    // Build this completion's frame from its backing, then
                    // deliver it on the one path all presenters share.
                    let frame = match &slot.backing {
                        #[allow(unused_variables)] // the arms below are cfg-gated
                        TargetBacking::Readback {
                            buffer,
                            padded_bytes_per_row,
                        } => {
                            #[cfg(not(any(feature = "readback-frames", test)))]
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
                            #[cfg(any(feature = "readback-frames", test))]
                            {
                                let mapped = buffer.slice(..).get_mapped_range();
                                let frame_size = slot.size;
                                let mut pixels =
                                    vec![0_u8; (frame_size.width * frame_size.height * 4) as usize];
                                let tight = (frame_size.width * 4) as usize;
                                for (row, target) in pixels.chunks_exact_mut(tight).enumerate() {
                                    let start = row * *padded_bytes_per_row as usize;
                                    target.copy_from_slice(&mapped[start..start + tight]);
                                }
                                drop(mapped);
                                buffer.unmap();
                                if generation.cx.target_format() == wgpu::TextureFormat::Bgra8Unorm
                                {
                                    for pixel in pixels.as_chunks_mut::<4>().0 {
                                        pixel.swap(0, 2);
                                    }
                                }
                                Frame::Readback(RenderFrame::new(pixels, frame_size))
                            }
                        }
                        #[cfg(target_vendor = "apple")]
                        TargetBacking::IoSurface { surface } => {
                            // SAFETY: the pool's slot owns the retained surface
                            // and the frame is delivered synchronously, so it
                            // stays alive across the present call.
                            let ptr = std::ptr::NonNull::new(surface.as_ref()
                                as *const objc2_io_surface::IOSurfaceRef
                                as *mut std::ffi::c_void)
                            .expect("an IOSurface pointer is never null");
                            Frame::Surface(unsafe { SharedSurface::from_raw(ptr, slot.size) })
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
                    #[cfg(target_vendor = "apple")]
                    if matches!(slot.backing, TargetBacking::IoSurface { .. }) {
                        generation.shown = Some(index);
                    }
                    self.stats.displayed += 1;
                    (self.event_sink)(RenderEvent::Stats(stats_snapshot(
                        self.stats,
                        self.timings,
                        Some((generation.cx.generation, facts)),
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

    /// Renders and submits one frame for the tick at `now` (queued at
    /// `queued_at`), and returns the restart cause when the scene's `render`
    /// failed. A tick produces
    /// nothing — counted in the statistics — while the viewport is
    /// invisible or zero-sized (`skipped_invisible`), while the frame-rate
    /// cap holds a render back (`skipped_capped`), and while every target
    /// slot is still in flight (`skipped_busy`). A tick with nothing to
    /// draw (on-demand and clean) passes quietly.
    pub(crate) fn render_on_tick(&mut self, now: f64, queued_at: Instant) -> Option<RenderError> {
        let generation = self.generation.as_mut()?;
        if !self.control.visible() || self.control.size().is_empty() {
            self.stats.skipped_invisible += 1;
            return None;
        }
        let max_size = generation.cx.capabilities().max_size;
        if self.control.size().width > max_size || self.control.size().height > max_size {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                codes::QUOTA_EXCEEDED,
                format!(
                    "render target {}x{} exceeds the configured quota",
                    self.control.size().width,
                    self.control.size().height
                ),
            )));
            self.schedule.dirty = false;
            return None;
        }
        if !self.control.size().is_empty()
            && generation.pool.size() != self.control.size()
            && !generation.pool.any_in_flight()
        {
            let capabilities = generation.cx.capabilities();
            generation.pool = match TargetPool::build(
                &generation.cx.device,
                self.control.size(),
                &capabilities,
                self.presenter.allow_shared(),
                self.options.slots,
            ) {
                Ok(pool) => pool,
                Err(error) => {
                    // A native presenter has no readback fallback: report
                    // the unavailable zero-copy target and restart.
                    (self.event_sink)(RenderEvent::Error(error.clone()));
                    return Some(error);
                }
            };
            generation.shown = None;
            self.schedule.dirty = true;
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
                return None;
            }
        }
        self.pacing.tick_to_render.record(queued_at.elapsed());
        let Some(index) = generation.pool.free_slot(generation.shown) else {
            self.stats.skipped_busy += 1;
            for (index, slot) in generation.pool.slots.iter().enumerate() {
                if slot.in_flight {
                    self.pacing.busy_in_flight += 1;
                } else if generation.shown == Some(index) {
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
        let slot = &mut generation.pool.slots[index];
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
        let mut encoder =
            generation
                .cx
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("nsh-render frame"),
                });
        let mut target = WgpuTarget {
            view: &slot.view,
            encoder: &mut encoder,
            size: self.control.size(),
            format: generation.cx.target_format(),
            serial,
            now: Instant::now(),
            readback: &mut generation.readback,
            generation: generation.cx.generation,
            events: &self.event_sink,
        };
        let encode_at = Instant::now();
        if let Err(error) = self.scene.render(&generation.cx, &mut target) {
            return Some(error);
        }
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
                        rows_per_image: Some(self.control.size().height),
                    },
                },
                wgpu::Extent3d {
                    width: self.control.size().width,
                    height: self.control.size().height,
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
                    width: self.control.size().width,
                    height: self.control.size().height,
                    depth_or_array_layers: 1,
                },
            );
        }
        let finished = encoder.finish();
        self.pacing.encode.record(encode_at.elapsed());
        generation.cx.queue.submit([finished]);
        // The frame is on the queue: the readback copies it carries can be
        // mapped now (wgpu refuses to submit a command buffer that uses a
        // buffer with a pending map).
        generation.readback.submit();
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
        if !self.diagnostics.forced_loss_fired
            && self.diagnostics.force_device_lost_at == Some(serial)
        {
            self.diagnostics.forced_loss_fired = true;
            log::warn!("NSH_RENDER_FORCE_DEVICE_LOST: destroying the device at frame {serial}");
            generation.cx.device.destroy();
        }
        let mapped = generation.completed_tx.clone();
        match &slot.backing {
            TargetBacking::Readback { buffer, .. } => {
                buffer
                    .slice(..)
                    .map_async(wgpu::MapMode::Read, move |result| {
                        let _ = mapped.send((
                            index,
                            Instant::now(),
                            result.map_err(|error| error.to_string()),
                        ));
                    });
            }
            #[cfg(target_vendor = "apple")]
            TargetBacking::IoSurface { .. } => {
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, Instant::now(), Ok(())));
                });
            }
            #[cfg(target_os = "windows")]
            TargetBacking::SharedTexture { .. } => {
                generation.cx.queue.on_submitted_work_done(move || {
                    let _ = mapped.send((index, Instant::now(), Ok(())));
                });
            }
        }
        self.emit_stats();
        None
    }
}
