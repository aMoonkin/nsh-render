//! One device generation's owned GPU state and the presenter facts it
//! reports.

use std::time::Instant;

use crossbeam_channel::{Receiver, Sender};
use nsh_render_core::RenderStats;

use super::pacing::Timings;
use crate::present::host::HostTargets;
use crate::present::{PoolDecision, PoolPlan, PresenterFacts, TargetPool};
use crate::texel_readback::TexelReadbackService;
use crate::{GpuProfiler, WgpuContext};

/// The live generation facts a stats snapshot reports: the generation, its
/// presenter path and pool, and the two byte counters (scene-side readback
/// and shared-cache occupancy).
#[derive(Clone, Copy)]
pub(crate) struct LiveFacts {
    pub(crate) generation: u64,
    pub(crate) presenter: PresenterFacts,
    pub(crate) scene_readback_bytes: u64,
    pub(crate) cache_bytes: u64,
}

/// Builds the stats snapshot to emit: the counters, the last completed
/// diagnostic second's timings and the live pool's presenter facts. The
/// presenter fields stay at their defaults before the first generation.
pub(crate) fn stats_snapshot(
    base: RenderStats,
    timings: Timings,
    live: Option<LiveFacts>,
) -> RenderStats {
    let mut stats = base;
    (stats.update_ms, stats.update_ms_max) = timings.update;
    (stats.encode_ms, stats.encode_ms_max) = timings.encode;
    stats.encode_ms_p95 = timings.encode_p95;
    (stats.gpu_ms, stats.gpu_ms_max) = timings.gpu;
    stats.gpu_ms_p95 = timings.gpu_p95;
    (stats.present_ms, stats.present_ms_max) = timings.present;
    stats.present_ms_p95 = timings.present_p95;
    (stats.slot_cycle_ms, stats.slot_cycle_ms_max) = timings.cycle;
    if let Some(live) = live {
        let facts = live.presenter;
        stats.generation = live.generation;
        stats.present_mode = facts.present_mode;
        stats.target = facts.target;
        stats.target_bytes = facts.target_bytes;
        stats.pool_slots = facts.pool_slots;
        stats.pool_in_flight = facts.pool_in_flight;
        stats.readback_bytes = facts.readback_bytes;
        stats.scene_readback_bytes = live.scene_readback_bytes;
        stats.cache_bytes = live.cache_bytes;
    }
    stats
}

/// One frame completion of the current generation: slot index, when the
/// completion callback fired, and the map/submission result. The frame's
/// identity is the outlet's to stamp, so a completion carries no serial.
pub(crate) type Completion = (usize, Instant, Result<(), String>);

/// The presentation targets of one device generation.
///
/// A worker either owns its presentation pool (stage 1) or renders into the
/// host's pool (stage 2); the two are mutually exclusive, so a generation
/// carries exactly one. Both variants own GPU resources that must die before
/// the generation's device.
pub(crate) enum PresentationPool {
    /// The worker's own presentation pool: readback, IOSurface or shared
    /// textures.
    Owned(TargetPool),
    /// The host-owned adapter and its per-slot import cache.
    Host(HostTargets),
}

impl PresentationPool {
    /// The presenter facts the active pool reports.
    pub(crate) fn facts(&self) -> PresenterFacts {
        match self {
            Self::Owned(pool) => pool.facts(),
            Self::Host(host) => host.facts(),
        }
    }

    /// Whether any frame (worker-owned or host-owned) is in flight.
    pub(crate) fn any_in_flight(&self) -> bool {
        match self {
            Self::Owned(pool) => pool.any_in_flight(),
            Self::Host(host) => host.any_in_flight(),
        }
    }
}

/// Everything derived from one device generation: the presentation targets,
/// the generation's texel readback service and the shared context, plus the
/// completion channel.
///
/// Field order is the ownership contract: `pool` (whose Windows slots hold
/// adopted D3D12 textures and whose host variant holds imported textures and
/// in-flight leases), `readback` (whose staging buffers belong to the device)
/// and `profiler` come before `cx`. Fields drop in declaration order, so
/// those resources die before the device they belong to — the spike crashed
/// when an adopted texture outlived its device. A restart drops the whole
/// value, releasing every unsubmitted host target back to the host's pool
/// and every imported texture with the lost device; late completion callbacks
/// then fail to send on the dropped channel, so no stale frame can be
/// delivered.
pub(crate) struct DeviceGeneration {
    /// The generation's presentation targets: the worker's own pool or the
    /// host-owned adapter.
    pub(crate) pool: PresentationPool,
    pub(crate) readback: TexelReadbackService,
    /// The generation's timestamp query ring. Declared before `cx` for the
    /// same reason as the pool and the readback service: its query sets and
    /// buffers belong to the device and must die before it.
    pub(crate) profiler: GpuProfiler,
    /// Linux: exported external sync semaphores kept alive until their
    /// submission completes (or the generation is dropped after an idle).
    #[cfg(target_os = "linux")]
    pub(crate) semaphore_reaper: Option<std::sync::Arc<crate::present::dmabuf::SemaphoreReaper>>,
    pub(crate) cx: WgpuContext,
    pub(crate) established: Instant,
    pub(crate) completed_tx: Sender<Completion>,
    pub(crate) completed: Receiver<Completion>,
}

impl DeviceGeneration {
    /// The presenter facts the active pool reports.
    pub(crate) fn facts(&self) -> PresenterFacts {
        self.pool.facts()
    }

    /// Whether any frame (worker-owned or host-owned) is in flight.
    pub(crate) fn any_in_flight(&self) -> bool {
        self.pool.any_in_flight()
    }

    /// The generation, presenter facts and byte counters a stats snapshot
    /// reports.
    pub(crate) fn live_facts(&self) -> LiveFacts {
        LiveFacts {
            generation: self.cx.generation,
            presenter: self.facts(),
            scene_readback_bytes: self.readback.bytes_read(),
            cache_bytes: self.cx.cache_bytes(),
        }
    }
}

impl Drop for DeviceGeneration {
    fn drop(&mut self) {
        // A background resource creation that lands after its generation is
        // gone has no scene to serve: mark it cancelled so the completion is
        // discarded instead of cached for a dead worker.
        self.cx.cancel_async();
        #[cfg(target_os = "linux")]
        if let Some(reaper) = &self.semaphore_reaper
            && reaper.has_pending()
        {
            // An in-flight submission may still reference the semaphores.
            // Do not call vkDeviceWaitIdle: sibling workers share this
            // VkDevice/VkQueue and may be submitting concurrently. Polling
            // waits safely and fires on_submitted_work_done callbacks that
            // release their semaphores; anything still held (for example
            // after device loss) is destroyed below.
            // wgpu 29 panics inside `poll` on `VK_ERROR_DEVICE_LOST`
            // (`handle_error_fatal`); a drop must never unwind from here.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = self.cx.device.poll(wgpu::PollType::wait_indefinitely());
            }));
            reaper.destroy_all();
        }
    }
}

/// How many times one device generation rebuilds its shared pool after the
/// host reported its device replaced, before it settles on CPU readback.
#[cfg(target_os = "windows")]
pub(crate) const MAX_SHARED_RETRIES: u32 = 2;

/// The shared-pool retry budget of a fresh generation (zero where the
/// shared path does not exist).
pub(crate) fn shared_retry_budget() -> u32 {
    #[cfg(target_os = "windows")]
    {
        MAX_SHARED_RETRIES
    }
    #[cfg(not(target_os = "windows"))]
    {
        0
    }
}

/// The presenter fallback state of one worker generation: whether a shared
/// pool may still be tried and how many rebuilds are left.
pub(crate) struct PresenterState {
    /// Shared-pool rebuilds left in this generation.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) shared_retries_left: u32,
    /// The host said shared textures can never work here.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) shared_unsupported: bool,
}

impl Default for PresenterState {
    fn default() -> Self {
        Self {
            shared_retries_left: shared_retry_budget(),
            shared_unsupported: false,
        }
    }
}

impl PresenterState {
    /// Whether a new pool may try the shared-texture path.
    ///
    /// Only a live presenter can open a shared pool and report a consumed
    /// slot. A test build has no host behind it: a shared pool would stall
    /// after `TARGET_SLOTS` frames waiting for a release that never comes,
    /// and its frames carry no pixels for a test to read. A build that asks
    /// for `readback-frames` wants the pixels, so both cases take the
    /// readback pool; the shared path keeps its own coverage in
    /// `present::shared_texture`.
    pub(crate) fn allow_shared(&self) -> bool {
        #[cfg(all(target_os = "windows", not(any(test, feature = "readback-frames"))))]
        {
            !self.shared_unsupported
        }
        #[cfg(any(not(target_os = "windows"), test, feature = "readback-frames"))]
        {
            false
        }
    }

    /// Applies the pure presenter decision, consuming a retry when the pool
    /// is rebuilt and settling on readback when the host refuses the path.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn decide(
        &mut self,
        plan: PoolPlan,
        handshake: crate::present::Handshake,
        in_flight: bool,
    ) -> PoolDecision {
        let decision = crate::present::decide(plan, handshake, self.shared_retries_left, in_flight);
        match decision {
            PoolDecision::Keep => {}
            PoolDecision::Rebuild(_) => {
                self.shared_retries_left = self.shared_retries_left.saturating_sub(1);
            }
            PoolDecision::Fallback(_) => self.shared_unsupported = true,
        }
        decision
    }

    /// A fresh device generation gets fresh hands.
    pub(crate) fn reset(&mut self) {
        self.shared_retries_left = shared_retry_budget();
        self.shared_unsupported = false;
    }
}
