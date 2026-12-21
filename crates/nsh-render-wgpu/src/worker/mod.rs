//! The scene worker: its loop, messages, schedule, recovery, pacing and
//! frame rendering.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use nsh_render_core::{
    FrameFormat, PhysicalSize, RenderError, RenderStats, Targets, UpdateQueue, protocol::codes,
};

use crate::capabilities::{TargetCapabilities, texture_format_for};
use crate::control::ViewportControl;
use crate::gpu_profiler::GpuProfiler;
#[cfg(target_os = "windows")]
use crate::present::PoolDecision;
#[cfg(target_os = "linux")]
use crate::present::PoolPlan;
use crate::present::TargetPool;
use crate::present::host::HostTargets;
use crate::texel_readback::TexelReadbackService;
use crate::{
    EventSink, FrameOutlet, OverloadLatch, RenderEvent, WgpuContext, WgpuDeviceDomain, WgpuOptions,
    WgpuScene, emit_overload_recovered, event,
};

pub(crate) mod generation;
pub(crate) mod message;
pub(crate) mod pacing;
pub(crate) mod recovery;
pub(crate) mod render;
pub(crate) mod schedule;
#[cfg(test)]
mod tests;

pub(crate) use message::WorkerMessage;

use generation::{DeviceGeneration, PresentationPool, PresenterState};
use pacing::{PacingWindow, Timings};
use recovery::Diagnostics;
use schedule::RenderSchedule;

/// One scene's render worker: owns the scene, the pending updates and the
/// current device generation, and drives recovery after a failure.
/// The handles a worker shares with its handle and its domain's clock.
pub(crate) struct WorkerShared {
    pub(crate) overload: Arc<OverloadLatch>,
    pub(crate) control: Arc<ViewportControl>,
    pub(crate) shutdown: Arc<AtomicBool>,
    /// The worker's own sender: a completion callback nudges the worker
    /// through it, so a delivered frame does not wait out the poll.
    pub(crate) wake: Sender<WorkerMessage>,
}

pub(crate) struct Worker<S> {
    /// The worker's id, for the pacing log.
    pub(crate) id: u64,
    pub(crate) scene: S,
    pub(crate) domain: WgpuDeviceDomain,
    pub(crate) rx: Receiver<WorkerMessage>,
    pub(crate) outlet: FrameOutlet,
    /// The host's own target pool, when a view attached with one. The
    /// worker then renders into the host's slots and submits them back
    /// instead of presenting through `outlet` (stage 2).
    pub(crate) targets: Option<Arc<dyn Targets>>,
    pub(crate) event_sink: EventSink,
    pub(crate) options: WgpuOptions,
    pub(crate) diagnostics: Diagnostics,
    pub(crate) generation: Option<DeviceGeneration>,
    /// The generation of the last acquired device (0 before the first).
    pub(crate) previous_generation: u64,
    /// Linux: this worker's SDR target format preference after a presenter
    /// format fallback, overriding the domain hint for this worker only.
    #[cfg(target_os = "linux")]
    pub(crate) preferred_format: Option<FrameFormat>,
    /// Linux: the DMA-BUF source formats this worker has already attempted,
    /// so a duplicate or bounced fallback request cannot loop.
    #[cfg(target_os = "linux")]
    pub(crate) attempted_dmabuf_formats: Vec<FrameFormat>,
    /// The shared-pool fallback state of the current generation.
    pub(crate) presenter: PresenterState,
    /// Whether the granted-target report (`targetChanged`) was emitted: it
    /// goes out once per worker, after the first successful establish —
    /// a restart grants the same capabilities, so re-reporting would be
    /// noise.
    pub(crate) target_reported: bool,
    /// The viewport state shared with the handle and the clock.
    pub(crate) control: Arc<ViewportControl>,
    /// Set by the handle before its wake; the worker's shutdown truth.
    pub(crate) shutdown: Arc<AtomicBool>,
    /// The worker's own channel sender: completion callbacks wake it here.
    pub(crate) wake: Sender<WorkerMessage>,
    /// The visibility the worker last acted on.
    pub(crate) was_visible: bool,
    /// The scale factor last applied to the generation's context.
    pub(crate) last_scale_factor: f32,
    /// The control plane's reset epoch when the worker last applied a
    /// reset: an update stamped with an older epoch was queued before it
    /// and is dropped when drained.
    pub(crate) applied_reset_epoch: u64,
    /// Restarts since the last generation that reached `stable_for`.
    pub(crate) restart_streak: u32,
    pub(crate) updates: UpdateQueue,
    /// The overload episode shared with the handle.
    pub(crate) overload: Arc<OverloadLatch>,
    /// The worker's completed loop turns, shared with the handle.
    pub(crate) progress: Arc<AtomicU64>,
    /// The submit-side frame counter: it names frames for the scene's
    /// readback correlation and the forced-loss diagnostic. The delivered
    /// identity is the outlet's to stamp, so this counter never leaves the
    /// worker.
    pub(crate) serial: u64,
    pub(crate) stats: RenderStats,
    /// What is dirty, what tick is owed and the stall/rate bookkeeping.
    pub(crate) schedule: RenderSchedule,
    /// The per-second pacing diagnostics window.
    pub(crate) pacing: PacingWindow,
    /// The last completed diagnostic second's timings: the stats carry
    /// this snapshot, so a mid-window frame reports the previous full
    /// second, never a partially accumulated one.
    pub(crate) timings: Timings,
    pub(crate) running: bool,
    /// The presenter refused a zero-copy target and this build has no
    /// readback fallback: the error was reported and no new pool is built.
    pub(crate) presenter_failed: bool,
    /// The host's target handle cannot be imported on this backend: the
    /// unsupported error was reported once.
    pub(crate) host_unsupported_reported: bool,
}

/// Why the worker wakes without a message: to collect a frame completion
/// (and sample slot releases), or to open the stall valve.
enum Wake {
    Completion(Instant),
    Stall(Instant),
}

impl Wake {
    fn deadline(&self) -> Instant {
        match self {
            Self::Completion(deadline) | Self::Stall(deadline) => *deadline,
        }
    }
}

/// A dirty worker whose clock stalls still renders: without this valve a
/// display link that never fires would wedge the viewport. Long enough
/// never to fire between the ticks of a healthy clock.
const STALL_AFTER: Duration = Duration::from_millis(50);

/// While a frame's completion is outstanding the worker wakes this often
/// to collect it, so a delivered frame does not wait for the next tick. The
/// completion callback also sends a `Wake`, so this is the fallback for a
/// full channel, not the latency path: a delivered frame is collected on
/// the callback's own turn.
const COMPLETION_POLL: Duration = Duration::from_millis(1);

/// The contract frame format matching a wgpu target texture format.
#[cfg(target_os = "linux")]
fn frame_format_for_texture(format: wgpu::TextureFormat) -> Option<FrameFormat> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm => Some(FrameFormat::Rgba8),
        wgpu::TextureFormat::Bgra8Unorm => Some(FrameFormat::Bgra8),
        _ => None,
    }
}

impl<S: WgpuScene> Worker<S> {
    #[allow(clippy::too_many_arguments)] // one worker per view; the parts are its identity
    pub(crate) fn new(
        id: u64,
        scene: S,
        domain: WgpuDeviceDomain,
        rx: Receiver<WorkerMessage>,
        outlet: FrameOutlet,
        event_sink: EventSink,
        targets: Option<Arc<dyn Targets>>,
        shared: WorkerShared,
    ) -> Self {
        let WorkerShared {
            overload,
            control,
            shutdown,
            wake,
        } = shared;
        let options = domain.options().clone();
        let updates = UpdateQueue::new(options.update_capacity.max(1));
        Self {
            id,
            scene,
            domain,
            rx,
            outlet,
            targets,
            event_sink,
            options,
            diagnostics: Diagnostics::from_env(),
            generation: None,
            previous_generation: 0,
            #[cfg(target_os = "linux")]
            preferred_format: None,
            #[cfg(target_os = "linux")]
            attempted_dmabuf_formats: Vec::new(),
            presenter: PresenterState::default(),
            target_reported: false,
            control: control.clone(),
            shutdown,
            wake,
            was_visible: control.visible(),
            last_scale_factor: control.scale_factor(),
            applied_reset_epoch: 0,
            restart_streak: 0,
            updates,
            overload,
            // Replaced by `spawn` with the handle's counter.
            progress: Arc::new(AtomicU64::new(0)),
            schedule: RenderSchedule::new(),
            serial: 0,
            stats: RenderStats::default(),
            pacing: PacingWindow::default(),
            timings: Timings::default(),
            running: true,
            presenter_failed: false,
            host_unsupported_reported: false,
        }
    }

    pub(crate) fn run(&mut self) {
        if let Err(cause) = self.establish() {
            self.restart(cause);
        }
        while self.running && !self.shutdown.load(Ordering::Acquire) {
            self.iterate();
        }
        if self.generation.is_some() {
            self.scene.teardown();
        }
    }

    /// Tears the scene down, acquires the domain's device — creating the next
    /// generation when the caller's is still current — and sets the scene up
    /// on the fresh context. The target pool and the completion channel are
    /// rebuilt from the new device; queued updates stay queued.
    fn establish(&mut self) -> Result<(), RenderError> {
        // The contract is `teardown` then `setup` on the fresh context: the
        // scene keeps its CPU state and rebuilds every GPU resource.
        self.scene.teardown();
        #[cfg(target_os = "linux")]
        let mut preferred = self.preferred_format;
        #[cfg(not(target_os = "linux"))]
        let preferred = None;
        // Stage 2: the host-owned pool's granted format is the authority the
        // scene's pipelines must match. Reconcile the domain's SDR
        // preference with it before `scene.setup` bakes the format into
        // pipelines; an unsupported host format or an adapter that cannot
        // render it falls back to the worker's own portable readback pool
        // instead of drawing through a mismatched pipeline.
        let host_description = self.targets.as_ref().map(|targets| targets.description());
        if let Some(description) = host_description
            && matches!(description.format, FrameFormat::Rgba8 | FrameFormat::Bgra8)
        {
            self.domain.prefer_target_format(description.format);
            #[cfg(target_os = "linux")]
            {
                preferred = Some(description.format);
            }
        }
        let cx = self.domain.acquire_preferred(
            self.previous_generation,
            self.event_sink.clone(),
            preferred,
        )?;
        if let Some(description) = host_description
            && texture_format_for(description.format) != Some(cx.target_format())
        {
            log::warn!(
                "render worker of domain {}: host target grants {:?} but the adapter \
                 resolved {:?}; falling back to CPU readback",
                self.domain.id(),
                description.format,
                cx.target_format()
            );
            self.targets = None;
            self.control.reject_dmabuf();
        }
        let first_generation = self.previous_generation == 0;
        self.install_generation(cx, first_generation, None)
    }

    /// Installs a freshly established context: the scene's `setup`, the
    /// presentation pool, the profiler and the generation record.
    fn install_generation(
        &mut self,
        cx: WgpuContext,
        first_generation: bool,
        previous_capabilities: Option<TargetCapabilities>,
    ) -> Result<(), RenderError> {
        // The outlet stamps every delivery of this device generation with
        // it: a frame of the superseded generation then never passes the
        // gate. The serial keeps climbing across the rebuild.
        self.outlet.set_generation(cx.generation);
        let scale = self.control.scale_factor();
        cx.set_scale_factor(scale);
        self.last_scale_factor = scale;
        self.diagnostics.setup_calls += 1;
        if self.diagnostics.force_setup_failure_at == Some(self.diagnostics.setup_calls) {
            return Err(RenderError::new(
                codes::FORCED_FAILURE,
                "setup forced to fail by NSH_RENDER_FORCE_SETUP_FAILURE",
            ));
        }
        self.scene.setup(&cx)?;
        self.previous_generation = cx.generation;
        let capabilities = cx.capabilities();
        let downgrades = cx.downgrades().to_vec();
        #[cfg(target_os = "linux")]
        let dmabuf_modifiers = cx.dmabuf_modifiers(capabilities.format);
        #[cfg(not(target_os = "linux"))]
        let dmabuf_modifiers: Vec<u64> = Vec::new();
        // A zero-sized viewport gets no targets until it has an extent.
        let pool_size = if self.control.size().is_empty() {
            PhysicalSize::new(1, 1)
        } else {
            self.control.size()
        };
        // A fresh device generation gets fresh hands: the host may
        // consume shared textures now even if it could not before.
        self.presenter.reset();
        self.presenter_failed = false;
        // Stage 2: a host-owned pool replaces the worker's own presentation
        // pool. The import cache and every in-flight target live on the
        // generation (and die before its device on a restart).
        let pool = match self.targets.clone() {
            Some(targets) if !self.control.dmabuf_unsupported() => {
                PresentationPool::Host(HostTargets::new(targets))
            }
            _ => PresentationPool::Owned(TargetPool::build_with_dmabuf(
                &cx.device,
                pool_size,
                &capabilities,
                self.presenter.allow_shared(),
                self.options.slots,
                !self.control.dmabuf_unsupported(),
                &dmabuf_modifiers,
            )?),
        };
        let zero_copy = pool.facts().zero_copy;
        if first_generation {
            // The worker's first device: reports which backend and adapter
            // the domain granted, before the first frame's statistics. It
            // goes out after the pool is built so `zeroCopy` describes the
            // presentation path frames will actually take.
            event::emit(
                &self.event_sink,
                &event::DeviceReady {
                    domain_id: self.domain.id(),
                    backend: cx.adapter.backend,
                    adapter: cx.adapter.name.clone(),
                    adapter_luid: cx.adapter_luid(),
                    generation: cx.generation,
                    zero_copy,
                },
            );
        }
        let (completed_tx, completed) = crossbeam_channel::unbounded();
        if let Some(previous) = previous_capabilities {
            if previous != capabilities {
                event::emit(
                    &self.event_sink,
                    &event::TargetChanged {
                        requested: &self.options.target,
                        granted: &capabilities,
                        reasons: &downgrades,
                    },
                );
                self.target_reported = true;
            }
        } else if !self.target_reported {
            self.target_reported = true;
            if !downgrades.is_empty() {
                event::emit(
                    &self.event_sink,
                    &event::TargetChanged {
                        requested: &self.options.target,
                        granted: &capabilities,
                        reasons: &downgrades,
                    },
                );
            }
        }
        let readback = TexelReadbackService::new(cx.device.clone());
        // The profiler's ring must cover every slot the frame can name: a
        // host may grant more slots than the worker's own options.
        let profile_slots = self
            .targets
            .as_ref()
            .map_or(self.options.slots, |targets| {
                targets.description().slot_count.max(self.options.slots)
            })
            .max(1);
        let profiler = GpuProfiler::new(&cx.device, &cx.queue, profile_slots);
        #[cfg(target_os = "linux")]
        let semaphore_reaper = crate::present::dmabuf::sync_fd_reaper(&cx.device);
        self.generation = Some(DeviceGeneration {
            pool,
            readback,
            profiler,
            #[cfg(target_os = "linux")]
            semaphore_reaper,
            cx,
            established: Instant::now(),
            completed_tx,
            completed,
        });
        self.schedule.dirty = true;
        // The fresh generation's slots are all free: no deferred retry.
        self.schedule.busy_deferred = false;
        // The fresh generation's first render is due at once, whatever the
        // cap bookkeeping said for the old one.
        self.schedule.last_render_now = None;
        // A recovered worker has work again: publish the demand and wake a
        // platform clock that paused while the viewport was idle (or whose
        // link went with the hidden window during recovery).
        self.control.set_worker_needs_tick(true);
        self.domain.notify_wake();
        Ok(())
    }

    /// Rebuilds only this worker's generation on the existing healthy shared
    /// device after a DMA-BUF format fallback, reusing its `SharedDevice`.
    #[cfg(target_os = "linux")]
    fn rebuild_worker_generation(
        &mut self,
        preferred: Option<FrameFormat>,
        wanted: Option<(FrameFormat, wgpu::TextureFormat)>,
    ) -> Result<(), RenderError> {
        let previous_capabilities = self
            .generation
            .as_ref()
            .map(|generation| generation.cx.capabilities());
        self.generation = None;
        self.scene.teardown();
        let cx = self.domain.reacquire_shared(
            self.previous_generation,
            self.event_sink.clone(),
            preferred,
        )?;
        if let Some((alternate, wanted)) = wanted
            && cx.target_format() != wanted
        {
            log::warn!(
                "render worker of domain {}: the adapter cannot render {alternate:?} as an \
                 SDR target; falling back to CPU readback",
                self.domain.id()
            );
            self.control.reject_dmabuf();
        }
        self.install_generation(cx, false, previous_capabilities)
    }

    /// One turn of the worker loop: finish completed frames, notice a lost
    /// or replaced device, block for a message, apply updates and — only
    /// when a tick (or the stall valve) asked for one — render one frame.
    /// Rebuilds the shared pool after the host refused it: once more as a
    /// shared pool when its device was merely in flux, then — after
    /// [`MAX_SHARED_RETRIES`] — as the portable CPU readback. Late frames of
    /// the refused pool are still on the queue, so the rebuild waits for them.
    fn maintain_shared_pool(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if self.presenter_failed {
                return;
            }
            let Some((plan, handshake, in_flight, size, capabilities)) = (|| {
                let generation = self.generation.as_ref()?;
                // Stage 2 has no worker-owned shared pool to maintain.
                let PresentationPool::Owned(pool) = &generation.pool else {
                    return None;
                };
                let plan = pool.plan();
                let shared = pool.shared_pool()?;
                let in_flight = pool.any_in_flight();
                let size = pool.size();
                Some((
                    plan,
                    shared.handshake(),
                    in_flight,
                    size,
                    generation.cx.capabilities(),
                ))
            })() else {
                return;
            };
            let rebuild_shared = match self.presenter.decide(plan, handshake, in_flight) {
                PoolDecision::Keep => return,
                PoolDecision::Rebuild(_) => {
                    log::warn!(
                        "render worker of domain {}: rebuilding the shared texture pool after \
                         the host's device changed",
                        self.domain.id()
                    );
                    true
                }
                PoolDecision::Fallback(_) => {
                    // A native presenter has no CPU-readback fallback: report
                    // the unavailable zero-copy path once and stop rebuilding.
                    (self.event_sink)(RenderEvent::Error(RenderError::new(
                        codes::FEATURE_UNAVAILABLE,
                        "the host cannot consume shared textures, and this presenter does \
                         not fall back to a CPU readback",
                    )));
                    self.presenter_failed = true;
                    return;
                }
            };
            let Some(generation) = self.generation.as_mut() else {
                return;
            };
            match TargetPool::build(
                &generation.cx.device,
                size,
                &capabilities,
                rebuild_shared,
                self.options.slots,
            ) {
                Ok(pool) => generation.pool = PresentationPool::Owned(pool),
                Err(error) => {
                    (self.event_sink)(RenderEvent::Error(error));
                    self.presenter_failed = true;
                    return;
                }
            }
            self.schedule.dirty = true;
        }
    }

    /// Rebuilds a Linux DMA-BUF pool as CPU readback after the host
    /// presenter reported that it cannot import the exported frames. The
    /// rebuild waits until every submitted frame has drained, so no exported
    /// descriptor is torn down while the worker still uses it.
    fn maintain_linux_pool(&mut self) {
        #[cfg(target_os = "linux")]
        {
            if self.presenter_failed || !self.control.dmabuf_unsupported() {
                return;
            }
            let Some(generation) = self.generation.as_ref() else {
                return;
            };
            if matches!(generation.pool, PresentationPool::Host(_)) {
                let (size, capabilities, in_flight) = match &generation.pool {
                    PresentationPool::Host(host) => (
                        host.description().size,
                        generation.cx.capabilities(),
                        host.any_in_flight(),
                    ),
                    PresentationPool::Owned(_) => return,
                };
                if in_flight {
                    // Wait until every host-owned frame has drained before
                    // dropping the adapter that owns their leases.
                    return;
                }
                log::warn!(
                    "render worker of domain {}: the presenter rejected the host DMA-BUF \
                     targets; switching to a worker-owned CPU readback pool",
                    self.domain.id()
                );
                self.targets = None;
                let Some(generation) = self.generation.as_mut() else {
                    return;
                };
                let size = if size.is_empty() {
                    let control = self.control.size();
                    if control.is_empty() {
                        PhysicalSize::new(1, 1)
                    } else {
                        control
                    }
                } else {
                    size
                };
                match TargetPool::build_with_dmabuf(
                    &generation.cx.device,
                    size,
                    &capabilities,
                    false,
                    self.options.slots,
                    false,
                    &[],
                ) {
                    Ok(pool) => {
                        generation.pool = PresentationPool::Owned(pool);
                        self.schedule.dirty = true;
                        self.control.request_dirty();
                    }
                    Err(error) => {
                        (self.event_sink)(RenderEvent::Error(error));
                        self.presenter_failed = true;
                    }
                }
                return;
            }
            let Some((plan, in_flight, size, capabilities)) = (|| {
                let generation = self.generation.as_ref()?;
                let PresentationPool::Owned(pool) = &generation.pool else {
                    return None;
                };
                Some((
                    pool.plan(),
                    pool.any_in_flight(),
                    pool.size(),
                    generation.cx.capabilities(),
                ))
            })() else {
                return;
            };
            if plan != PoolPlan::DmaBuf || in_flight {
                return;
            }
            log::warn!(
                "render worker of domain {}: the presenter rejected DMA-BUF frames; \
                 rebuilding the target pool as CPU readback",
                self.domain.id()
            );
            let Some(generation) = self.generation.as_mut() else {
                return;
            };
            match TargetPool::build_with_dmabuf(
                &generation.cx.device,
                size,
                &capabilities,
                false,
                self.options.slots,
                false,
                &[],
            ) {
                Ok(pool) => {
                    generation.pool = PresentationPool::Owned(pool);
                    self.schedule.dirty = true;
                    self.control.request_dirty();
                }
                Err(error) => {
                    (self.event_sink)(RenderEvent::Error(error));
                    self.presenter_failed = true;
                }
            }
        }
    }

    /// Switches this worker's preferred SDR target format after the Linux
    /// presenter rejected the current DMA-BUF format, rebuilding only this
    /// worker's generation on the existing healthy shared device. On an
    /// adapter that cannot render the alternate, a host-owned target pool
    /// that cannot change layout, or a duplicate/looped request after both
    /// formats failed, falls back to the portable CPU-readback pool.
    #[cfg(target_os = "linux")]
    fn apply_fallback_dmabuf_format(&mut self, alternate: FrameFormat) {
        if self.control.dmabuf_unsupported() {
            return;
        }
        let Some(wanted) = texture_format_for(alternate) else {
            log::warn!(
                "render worker of domain {}: unsupported DMA-BUF fallback format {alternate:?}",
                self.domain.id()
            );
            self.control.reject_dmabuf();
            if let Err(cause) = self.rebuild_worker_generation(self.preferred_format, None) {
                self.restart(cause);
            }
            self.schedule.dirty = true;
            return;
        };
        let active_format = self
            .generation
            .as_ref()
            .and_then(|generation| frame_format_for_texture(generation.cx.target_format()));
        if active_format == Some(alternate) {
            self.schedule.dirty = true;
            return;
        }
        if self.attempted_dmabuf_formats.contains(&alternate) {
            let both_tried = self.attempted_dmabuf_formats.contains(&FrameFormat::Rgba8)
                && self.attempted_dmabuf_formats.contains(&FrameFormat::Bgra8);
            if both_tried {
                self.control.reject_dmabuf();
                if let Err(cause) = self.rebuild_worker_generation(self.preferred_format, None) {
                    self.restart(cause);
                }
            }
            self.schedule.dirty = true;
            return;
        }
        if let Some(active) = active_format
            && !self.attempted_dmabuf_formats.contains(&active)
        {
            self.attempted_dmabuf_formats.push(active);
        }
        self.attempted_dmabuf_formats.push(alternate);
        let mut wanted_check = Some((alternate, wanted));
        if self.targets.is_some() {
            // A host-owned target pool's format cannot be renegotiated from
            // the worker: release it and fall back to the worker's own
            // portable readback pool, keeping the format it was rendering.
            self.targets = None;
            self.control.reject_dmabuf();
            if self.preferred_format.is_none() {
                self.preferred_format = active_format;
            }
            wanted_check = None;
        } else {
            self.preferred_format = Some(alternate);
        }
        log::warn!(
            "render worker of domain {}: presenter rejected {:?} DMA-BUF frames; switching this \
             worker to {alternate:?}",
            self.domain.id(),
            active_format
        );
        if let Err(cause) = self.rebuild_worker_generation(self.preferred_format, wanted_check) {
            self.restart(cause);
        }
        self.schedule.dirty = true;
    }

    fn iterate(&mut self) {
        if self.shutdown.load(Ordering::Acquire) {
            self.running = false;
            return;
        }
        if let Some(cause) = self.restart_cause() {
            self.restart(cause);
            return;
        }
        if let Some(cause) = self.collect_completed() {
            self.restart(cause);
            return;
        }
        self.maintain_shared_pool();
        self.sync_control();
        self.maintain_linux_pool();
        let wake = self.wake_at();
        let message = match wake.as_ref() {
            Some(wake) => self
                .rx
                .recv_timeout(wake.deadline().saturating_duration_since(Instant::now())),
            None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match message {
            Ok(message) => self.apply_message(message),
            // A stall deadline expiring means the clock stalled. A
            // completion poll expiring means the frame is not done yet;
            // the top of the next turn collects it.
            Err(RecvTimeoutError::Timeout) => {
                if matches!(wake, Some(Wake::Stall(_))) {
                    self.stalled_tick();
                }
            }
            Err(RecvTimeoutError::Disconnected) => self.running = false,
        }
        if !self.running {
            return;
        }
        while let Ok(message) = self.rx.try_recv() {
            self.apply_message(message);
            if !self.running {
                return;
            }
        }
        // A control change that landed while this turn was blocked (a
        // resize, scale change, render scale or a control-plane reset) is
        // state, not a message: act on it before rendering, so the frame is
        // drawn at the extent and scale the handle last published.
        self.sync_control();
        // The presenter may have rejected DMA-BUF frames while this turn was
        // blocked: rebuild the pool before the owed tick renders, so the
        // first fallback frame is not dropped.
        self.maintain_linux_pool();
        if let Some(generation) = self.generation.as_ref() {
            let updates = self.updates.drain();
            if !updates.is_empty() {
                let updated_at = Instant::now();
                for update in updates {
                    if let Err(error) = self.scene.update(&generation.cx, update) {
                        (self.event_sink)(RenderEvent::Error(error));
                    }
                }
                self.pacing.update.record(updated_at.elapsed());
            }
        }
        if let Some((now, queued_at)) = self.schedule.pending_tick.take() {
            if let Some(cause) = self.render_on_tick(now, queued_at) {
                self.restart(cause);
                return;
            }
            if self.schedule.busy_deferred {
                // The tick's frame is owed but every slot was busy: keep
                // the tick pending; the completion poll retries it as soon
                // as a slot frees.
                self.schedule.pending_tick = Some((now, queued_at));
            }
        }
        // wgpu fires the device-lost callback from `poll`; polling every
        // turn keeps loss detection off the blocking path. The same poll
        // completes readback maps: their results go to the scene and may
        // make it dirty (a selection or highlight to draw).
        if let Some(generation) = self.generation.as_mut() {
            // Poll before reading any mapped buffer: a driver loss is
            // reported from this call, and a lost generation's pending
            // copies and timestamp samples must be dropped rather than read
            // from buffers that went with the device (wgpu panics on the
            // validation error). Each service re-checks the loss after its
            // own poll, not only from the value read here.
            let _ = generation.cx.device.poll(wgpu::PollType::Poll);
            let number = generation.cx.generation;
            let lost = || {
                self.domain.device_lost_since(number) || self.domain.current_generation() != number
            };
            let results = generation.readback.poll(&generation.cx.device, lost);
            if !results.is_empty() {
                for result in results {
                    self.scene.readback(&generation.cx, result);
                }
                self.schedule.dirty = true;
            }
            // GPU timestamps use the same per-turn poll; a collected sample
            // joins the diagnostic second's ring.
            for gpu_ms in generation.profiler.poll(&generation.cx.device, lost) {
                if let Ok(duration) = Duration::try_from_secs_f64(gpu_ms / 1000.0) {
                    self.pacing.gpu.record(duration);
                }
            }
        }
        self.log_pacing();
        self.update_demand();
        // One completed turn: a test's injected tick is now taken, so the
        // next tick cannot be folded into this one.
        self.progress.fetch_add(1, Ordering::Release);
    }

    /// Whether a frame's completion is still outstanding.
    fn frame_in_flight(&self) -> bool {
        self.generation
            .as_ref()
            .is_some_and(DeviceGeneration::any_in_flight)
    }

    /// When the worker next wakes without a message, and why: while a
    /// frame is in flight or a busy-skipped tick's render is still owed,
    /// soon, on the completion poll's cadence; while a render is due
    /// (dirty or continuous, visible, with an extent) but the clock
    /// stalled, at the stall deadline. `None`: block until a message
    /// arrives — an idle or invisible viewport sleeps.
    fn wake_at(&self) -> Option<Wake> {
        if self.frame_in_flight() || self.retry_due() {
            return Some(Wake::Completion(Instant::now() + COMPLETION_POLL));
        }
        if self.generation.is_none()
            || !(self.schedule.dirty || self.control.continuous())
            || !self.control.visible()
            || self.control.size().is_empty()
        {
            return None;
        }
        Some(Wake::Stall(self.schedule.last_tick_at + self.stall_after()))
    }

    /// Applies the shared control state the worker has not acted on yet:
    /// a visibility transition (the first tick after showing renders) and a
    /// scale-factor change (re-applied to the current context). The size,
    /// continuous mode and frame-rate cap are read where they are used.
    fn sync_control(&mut self) {
        let visible = self.control.visible();
        if visible != self.was_visible {
            self.was_visible = visible;
            if visible {
                self.schedule.dirty = true;
                self.schedule.last_tick_at = Instant::now();
            } else {
                // A hidden viewport owes no retries and never polls.
                self.schedule.busy_deferred = false;
            }
        }
        // A control change the handle made from any thread (an update, a
        // resize, a scale change, a reset, a switch to continuous) is
        // state, not a message: consume it here, so it is neither lost to a
        // full channel nor able to leave a paused clock asleep.
        if self.control.take_dirty_request() {
            self.schedule.dirty = true;
            // Publish the demand now, and wake again, rather than only at
            // the end of the turn: a wake listener that ran between the
            // request and this turn may already have seen a clean viewport
            // and paused the link. The turn is about to wait for the tick
            // that renders this frame; this is what resumes it.
            self.control.set_worker_needs_tick(true);
            self.domain.notify_wake();
        }
        // A reset that could not enter a full update channel travels here.
        // Applying it before the channel is drained keeps the reset's
        // place in the stream: everything already queued predates it and
        // is stale by definition.
        if let Some(epoch) = self.control.take_reset_request() {
            self.apply_reset();
            // The control plane's reset supersedes every update stamped
            // before it, wherever in the channel those are still waiting.
            self.applied_reset_epoch = self.applied_reset_epoch.max(epoch);
        }
        let scale = self.control.scale_factor();
        if scale.to_bits() != self.last_scale_factor.to_bits() {
            self.last_scale_factor = scale;
            if let Some(generation) = self.generation.as_ref() {
                generation.cx.set_scale_factor(scale);
            }
            // A scale change moves every logical coordinate: the frame the
            // worker owes must be drawn at the new scale, even if the
            // source was clean.
            self.schedule.dirty = true;
        }
        // The raw render scale is statistics only; the effective factor the
        // scene reads already carries it. A change still owes one frame so
        // the snapshot describing the new scale is emitted.
        let render_scale = self.control.render_scale();
        if render_scale.to_bits() != self.stats.render_scale.to_bits() {
            self.schedule.dirty = true;
        }
        self.stats.render_scale = render_scale;
    }

    /// Publishes the worker's own demand to the shared control state: dirty,
    /// continuous, a busy-deferred retry or a pending readback. A transition
    /// from "nothing to do" to "work owed" wakes the platform's clock, so a
    /// paused display link resumes without waiting for an update that may
    /// have already been drained.
    fn update_demand(&self) {
        let demand = self.schedule.dirty
            || self.control.continuous()
            || self.schedule.busy_deferred
            || self
                .generation
                .as_ref()
                .is_some_and(|generation| generation.readback.has_pending());
        if self.control.set_worker_needs_tick(demand) {
            self.domain.notify_wake();
        }
    }

    pub(crate) fn apply_message(&mut self, message: WorkerMessage) {
        match message {
            WorkerMessage::Update { update, epoch } => {
                // A control-plane reset supersedes the updates the full
                // channel was still holding when it was requested: their
                // epoch is older, and applying them would resurrect state
                // the reset just dropped.
                if epoch < self.applied_reset_epoch {
                    return;
                }
                // An update stamped with a newer epoch was sent after a
                // reset that travelled on the control plane (the channel
                // was full). Apply that reset first: queueing the update
                // and clearing it afterwards would lose a post-reset write.
                if epoch > self.applied_reset_epoch {
                    if let Some(reset_epoch) = self.control.take_reset_request() {
                        self.apply_reset();
                        self.applied_reset_epoch = self.applied_reset_epoch.max(reset_epoch);
                    }
                    self.applied_reset_epoch = self.applied_reset_epoch.max(epoch);
                }
                let queued = self.updates.len();
                match self.updates.push(update) {
                    Ok(()) => {
                        // The queue folds adjacent writes of one state into
                        // the latest: a push that did not grow it was
                        // coalesced.
                        if self.updates.len() == queued {
                            self.stats.coalesced += 1;
                        }
                        if let Some(dropped) = self.overload.note_delivery() {
                            emit_overload_recovered(&self.event_sink, dropped);
                        }
                    }
                    // One error per overload episode; the rest only count.
                    Err(error) => {
                        if self.overload.note_drop() == 1 {
                            (self.event_sink)(RenderEvent::Error(RenderError::new(
                                error.code,
                                format!(
                                    "{}; further drops are counted, the last valid frame stays \
                                    on screen, and the application should resend its state or \
                                    call reset when overloadRecovered reports the total",
                                    error.message
                                ),
                            )));
                        }
                    }
                }
                self.schedule.dirty = true;
            }
            WorkerMessage::Tick {
                now,
                interval,
                queued_at,
            } => {
                self.schedule.stalled = false;
                self.schedule.last_tick_at = Instant::now();
                self.schedule.last_tick_now = now;
                self.stats.ticks += 1;
                self.stats.tick_timestamp = now;
                self.stats.tick_interval = interval;
                // A tick queued behind an unrendered one is folded into it:
                // the turn renders at most one frame, at the latest tick's
                // time.
                self.schedule.pending_tick = Some((now, queued_at));
                // A second of ticks closes the rate window, also for an
                // idle viewport, whose rate decays to zero.
                if let Some(start) = self.schedule.rate_start
                    && now - start >= 1.0
                {
                    self.stats.effective_rate =
                        self.schedule.rate_frames as f32 / (now - start) as f32;
                    self.schedule.rate_start = Some(now);
                    self.schedule.rate_frames = 0;
                    self.emit_stats();
                }
            }
            // A blocked worker runs one turn anyway: the housekeeping at
            // its top notices the lost or replaced device the wake
            // announces, and recovery starts while the viewport is hidden.
            WorkerMessage::Wake => {}
            // The application dropped its state or asked to start over:
            // pending updates predate the reset and are stale by definition,
            // and the overload episode (whose drops the resend will repair)
            // is forgotten. The scene forgets its derived CPU state and the
            // application resends its props; GPU resources are not rebuilt —
            // that is teardown/setup's job, on device recovery.
            WorkerMessage::Reset => self.apply_reset(),
            #[cfg(target_os = "linux")]
            WorkerMessage::FallbackDmaBufFormat(alternate) => {
                self.apply_fallback_dmabuf_format(alternate);
            }
        }
    }

    /// Applies one reset: the pending updates and the overload episode go,
    /// the scene forgets derived CPU state when a device exists, and the
    /// next turn owes a frame. Called from the ordered message and, when
    /// the channel was full, from the control plane.
    fn apply_reset(&mut self) {
        self.updates.clear();
        self.overload.clear();
        if let Some(generation) = self.generation.as_ref() {
            self.scene.reset(&generation.cx);
        }
        self.schedule.dirty = true;
        self.control.take_dirty_request();
    }
}
