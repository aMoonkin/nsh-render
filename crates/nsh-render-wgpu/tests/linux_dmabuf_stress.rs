//! Linux DMA-BUF stress and regression coverage.
//!
//! The fast tests exercise two viewports sharing one `WgpuDeviceDomain`:
//!
//! - `dmabuf_format_fallback_and_rejection_keep_sibling_viewports_isolated`
//!   drives the Linux presenter's format-fallback and unsupported-DMA-BUF
//!   recovery paths on one viewport and proves the shared device generation
//!   never advances, the sibling keeps rendering on generation 1 without a
//!   `DEVICE_LOST`, and the recovered viewport recycles its readback slots.
//! - `dmabuf_wraparound_resize_storm_and_recovery_keep_slots_bounded` holds
//!   the newest delivery like a presenter's `set_texture` does, storms rapid
//!   resizes (including a `0x0` pause and non-square sizes), cycles more than
//!   twelve frames through the three-slot pool, forces a device loss, and
//!   verifies every reported pool occupancy stays bounded while both
//!   viewports recover and render at the final extent.
//!
//! The ignored extended soak (`linux_dmabuf_extended_soak`) sustains three
//! viewports through 200 ticks of resizes, shared-cache churn and periodic
//! device losses while retaining deliveries. Run it with:
//!
//! `cargo test -p nsh-render-wgpu --test linux_dmabuf_stress -- --ignored`

#![cfg(target_os = "linux")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use nsh_render_core::{
    EventSink, FrameDelivery, FrameFormat, FrameOutlet, FrameSink, PhysicalSize, PresentMode,
    RenderError, RenderEvent, RenderStats, protocol::codes,
};
use nsh_render_wgpu::{
    RecoveryOptions, ResourceKey, WgpuContext, WgpuDeviceDomain, WgpuHandle, WgpuOptions,
    WgpuScene, WgpuTarget,
};

/// The depth of every viewport's target pool.
const SLOTS: usize = 3;
/// One churned shared-cache entry's declared size (extended soak only).
const CACHE_ENTRY_BYTES: u64 = 1024;
/// The shared cache's memory budget (extended soak only).
const CACHE_BUDGET: u64 = 16 * 1024;
/// Clock ticks driven by the extended soak.
const SOAK_TICKS: u64 = 200;
/// Viewports in the extended soak.
const SOAK_VIEWPORTS: usize = 3;

/// Locks a mutex, recovering a poisoned lock: a test assertion that panicked
/// while holding it must not cascade into a second panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// The recovery bounds the stress tests use: a short backoff so one forced
/// device loss recovers promptly on a software adapter.
fn recovery_options() -> RecoveryOptions {
    RecoveryOptions {
        max_attempts: 50,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(5),
    }
}

/// Ticks the domain clock by one 120 Hz step, always strictly forward (the
/// domain de-duplicates ticks at or before the last timestamp).
fn tick_clock(domain: &WgpuDeviceDomain, now: &mut f64) {
    *now += 1.0 / 120.0;
    domain.tick(*now, 1.0 / 120.0);
}

/// Waits for `condition`, panicking with `what` after `timeout`.
fn wait_until(what: &str, timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if condition() {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(2));
    }
}

/// What one viewport's scene recorded.
#[derive(Default)]
struct SceneCounters {
    setups: AtomicUsize,
    teardowns: AtomicUsize,
    renders: AtomicUsize,
    dropped: AtomicBool,
}

/// Shared-cache churn parameters of one viewport (extended soak only).
struct CacheChurn {
    viewport: usize,
    entry: u64,
    high_water: Arc<AtomicU64>,
}

/// The scene every stress viewport runs: a clear pass, with optional
/// per-frame shared-cache churn for the soak.
struct StressScene {
    counters: Arc<SceneCounters>,
    churn: Option<CacheChurn>,
}

impl StressScene {
    fn new(counters: Arc<SceneCounters>) -> Self {
        Self {
            counters,
            churn: None,
        }
    }

    fn with_churn(
        counters: Arc<SceneCounters>,
        viewport: usize,
        high_water: Arc<AtomicU64>,
    ) -> Self {
        Self {
            counters,
            churn: Some(CacheChurn {
                viewport,
                entry: 0,
                high_water,
            }),
        }
    }
}

impl WgpuScene for StressScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        self.counters.setups.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        self.counters.renders.fetch_add(1, Ordering::SeqCst);
        {
            let _pass = target
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("linux dmabuf stress pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: target.view,
                        resolve_target: target.resolve_target,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.05,
                                g: 0.06,
                                b: 0.08,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                        depth_slice: None,
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
        }
        if let Some(churn) = self.churn.as_mut() {
            let key = ResourceKey::new(
                format!("linux-dmabuf-soak-{}-{}", churn.viewport, churn.entry),
                0,
            );
            churn.entry += 1;
            let _: Arc<Vec<u8>> = cx.shared_resource_revisioned(key, CACHE_ENTRY_BYTES, || {
                Ok::<_, RenderError>(vec![0_u8; CACHE_ENTRY_BYTES as usize])
            })?;
            churn
                .high_water
                .fetch_max(cx.cache_stats().bytes, Ordering::SeqCst);
        }
        Ok(())
    }

    fn teardown(&mut self) {
        self.counters.teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for StressScene {
    fn drop(&mut self) {
        self.counters.dropped.store(true, Ordering::SeqCst);
    }
}

/// One frame delivery's identity, as the presenter observed it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeliveryRecord {
    serial: u64,
    generation: u64,
    size: PhysicalSize,
}

/// Everything one stress viewport's presenter observed.
#[derive(Default)]
struct ViewObservation {
    stats: Mutex<Vec<RenderStats>>,
    errors: Mutex<Vec<RenderError>>,
    deliveries: Mutex<Vec<DeliveryRecord>>,
    delivered: AtomicUsize,
    /// How often a retained delivery was replaced by a newer one.
    retained_replaced: AtomicUsize,
    /// The newest delivery, held like `RenderWidget`'s `set_texture` holds
    /// its texture until the next frame arrives.
    retained: Mutex<Option<FrameDelivery>>,
}

impl ViewObservation {
    fn latest_stats(&self) -> Option<RenderStats> {
        lock(&self.stats).last().copied()
    }

    fn stats(&self) -> Vec<RenderStats> {
        lock(&self.stats).clone()
    }

    fn errors(&self) -> Vec<RenderError> {
        lock(&self.errors).clone()
    }

    fn deliveries(&self) -> Vec<DeliveryRecord> {
        lock(&self.deliveries).clone()
    }

    fn delivered(&self) -> usize {
        self.delivered.load(Ordering::SeqCst)
    }

    fn has_loss(&self) -> bool {
        self.errors()
            .iter()
            .any(|error| error.code == codes::DEVICE_LOST)
    }
}

/// Wraps a frame sink that records each delivery's identity and either drops
/// it at once (`retain == false`) or holds the newest delivery until the next
/// frame replaces it (`retain == true`), the presenter `set_texture`
/// lifecycle.
fn frame_sink(observed: &Arc<ViewObservation>, retain: bool) -> FrameSink {
    let observed = observed.clone();
    Arc::new(move |delivery: FrameDelivery| {
        let record = DeliveryRecord {
            serial: delivery.serial(),
            generation: delivery.generation(),
            size: delivery.size(),
        };
        if retain {
            let previous = lock(&observed.retained).replace(delivery);
            if previous.is_some() {
                observed.retained_replaced.fetch_add(1, Ordering::SeqCst);
            }
            drop(previous);
        }
        lock(&observed.deliveries).push(record);
        observed.delivered.fetch_add(1, Ordering::SeqCst);
    })
}

fn event_sink(observed: &Arc<ViewObservation>) -> EventSink {
    let observed = observed.clone();
    Arc::new(move |event| match event {
        RenderEvent::Error(error) => lock(&observed.errors).push(error),
        RenderEvent::Stats(stats) => lock(&observed.stats).push(stats),
        _ => {}
    })
}

/// One spawned stress viewport and everything its test observes.
struct ViewportRig {
    handle: WgpuHandle,
    scene: Arc<SceneCounters>,
    observed: Arc<ViewObservation>,
}

impl ViewportRig {
    fn spawn(
        domain: &WgpuDeviceDomain,
        scene: StressScene,
        counters: Arc<SceneCounters>,
        observed: Arc<ViewObservation>,
        retain: bool,
    ) -> Self {
        let handle = domain.spawn(
            scene,
            FrameOutlet::new(frame_sink(&observed, retain)),
            event_sink(&observed),
        );
        Self {
            handle,
            scene: counters,
            observed,
        }
    }

    fn shutdown(&self) {
        self.handle.shutdown();
    }
}

/// A domain configured for the Linux stress tests: a software adapter is
/// accepted, the pool has `SLOTS` slots and recovery is fast.
fn stress_domain(memory_budget: Option<u64>) -> WgpuDeviceDomain {
    WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        slots: SLOTS,
        memory_budget,
        recovery: recovery_options(),
        ..Default::default()
    })
}

/// Waits until every worker has stopped and dropped its scene.
fn wait_for_shutdown(rigs: &[ViewportRig]) {
    for rig in rigs {
        rig.shutdown();
    }
    wait_until(
        "every stress worker to shut down",
        Duration::from_secs(5),
        || {
            rigs.iter()
                .all(|rig| rig.scene.dropped.load(Ordering::SeqCst))
        },
    );
}

/// Checks every stats snapshot a viewport reported against the pool's
/// invariants and the expected device generations.
fn assert_stats_bounded(rigs: &[ViewportRig], max_generation: u64) {
    for (index, rig) in rigs.iter().enumerate() {
        let snapshots = rig.observed.stats();
        assert!(!snapshots.is_empty(), "viewport {index} emitted no stats");
        for snapshot in &snapshots {
            assert_eq!(snapshot.pool_slots, SLOTS as u32, "{snapshot:?}");
            assert!(
                snapshot.pool_in_flight <= snapshot.pool_slots,
                "viewport {index} leaked an in-flight slot: {snapshot:?}"
            );
            assert!(
                (1..=max_generation).contains(&snapshot.generation),
                "viewport {index} reported an unexpected generation: {snapshot:?}"
            );
            assert!(
                !snapshot.target.is_empty(),
                "viewport {index} reported an empty target: {snapshot:?}"
            );
            let texels = u64::from(snapshot.target.width) * u64::from(snapshot.target.height);
            assert_eq!(
                snapshot.target_bytes,
                texels * 4,
                "viewport {index} target bytes disagree with the extent: {snapshot:?}"
            );
        }
        let seen = rig.observed.deliveries();
        assert!(
            seen.windows(2).all(|pair| pair[0].serial < pair[1].serial),
            "viewport {index} delivered frames out of serial order: {seen:?}"
        );
    }
}

#[test]
fn dmabuf_format_fallback_and_rejection_keep_sibling_viewports_isolated() {
    let initial = PhysicalSize::new(32, 24);
    let final_size = PhysicalSize::new(40, 24);
    let domain = stress_domain(None);
    let rigs: Vec<ViewportRig> = (0..2)
        .map(|_| {
            let counters = Arc::new(SceneCounters::default());
            let observed = Arc::new(ViewObservation::default());
            ViewportRig::spawn(
                &domain,
                StressScene::new(counters.clone()),
                counters,
                observed,
                false,
            )
        })
        .collect();
    for rig in &rigs {
        rig.handle.resize(initial);
        rig.handle.set_continuous(true);
    }

    let mut now = 0.10_f64;
    wait_until(
        "both viewports to reach steady state on generation 1",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed.delivered() >= 3
                    && rig
                        .observed
                        .latest_stats()
                        .is_some_and(|stats| stats.generation == 1 && stats.target == initial)
            })
        },
    );

    let generation_before = domain.current_generation();
    assert_eq!(generation_before, 1);
    let sibling_delivered = rigs[1].observed.delivered();
    let sibling_renders = rigs[1].scene.renders.load(Ordering::SeqCst);
    let viewport0_setups = rigs[0].scene.setups.load(Ordering::SeqCst);
    let viewport0_teardowns = rigs[0].scene.teardowns.load(Ordering::SeqCst);
    let sibling_setups = rigs[1].scene.setups.load(Ordering::SeqCst);
    let sibling_teardowns = rigs[1].scene.teardowns.load(Ordering::SeqCst);

    assert!(
        rigs[0].handle.fallback_dmabuf_format(FrameFormat::Bgra8),
        "the worker accepted the DMA-BUF format fallback"
    );
    wait_until(
        "viewport 0 to rebuild after the format fallback while the sibling renders on",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs[0].scene.setups.load(Ordering::SeqCst) > viewport0_setups
                && rigs[0].scene.teardowns.load(Ordering::SeqCst) > viewport0_teardowns
                && rigs[1].observed.delivered() > sibling_delivered
                && rigs[1].scene.renders.load(Ordering::SeqCst) > sibling_renders
                && rigs[1]
                    .observed
                    .latest_stats()
                    .is_some_and(|stats| stats.generation == 1)
        },
    );
    let post_fallback_delivered = rigs[0].observed.delivered();
    wait_until(
        "viewport 0 to deliver a frame after its format fallback rebuild",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs[0].observed.delivered() > post_fallback_delivered
                && rigs[0]
                    .observed
                    .latest_stats()
                    .is_some_and(|stats| stats.generation == 1)
        },
    );
    assert_eq!(
        rigs[1].scene.setups.load(Ordering::SeqCst),
        sibling_setups,
        "the format fallback must not rebuild the sibling's scene"
    );
    assert_eq!(
        rigs[1].scene.teardowns.load(Ordering::SeqCst),
        sibling_teardowns,
        "the format fallback must not tear down the sibling's scene"
    );
    // The fallback rebuilt only viewport 0's generation on the existing
    // shared device: the domain's device generation never advanced and the
    // sibling never saw a device loss.
    assert_eq!(
        domain.current_generation(),
        generation_before,
        "the format fallback must reuse the shared device"
    );
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            !rig.observed.has_loss(),
            "viewport {index} saw a device loss during the format fallback: {:?}",
            rig.observed.errors()
        );
        assert!(
            rig.observed
                .stats()
                .iter()
                .all(|stats| stats.generation == generation_before),
            "viewport {index} changed device generation during the format fallback"
        );
    }

    // Now reject DMA-BUF on viewport 0 while resizing it; the sibling stays
    // untouched and must keep rendering on generation 1.
    let resized = [
        PhysicalSize::new(48, 32),
        PhysicalSize::new(28, 40),
        final_size,
    ];
    rigs[0].handle.dmabuf_unsupported();
    for (index, size) in resized.iter().enumerate() {
        rigs[0].handle.resize(*size);
        tick_clock(&domain, &mut now);
        if index % 2 == 1 {
            tick_clock(&domain, &mut now);
        }
        thread::sleep(Duration::from_millis(2));
    }
    let final_texels = u64::from(final_size.width) * u64::from(final_size.height);
    wait_until(
        "viewport 0 to present readback frames at the final extent",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs[0].observed.latest_stats().is_some_and(|stats| {
                stats.generation == 1
                    && stats.target == final_size
                    && stats.target_bytes == final_texels * 4
                    && stats.present_mode == PresentMode::Readback
                    && stats.readback_bytes > 0
                    && stats.pool_slots == SLOTS as u32
                    && stats.pool_in_flight <= stats.pool_slots
            })
        },
    );
    let delivered_at_transition = rigs[0].observed.delivered();
    let sibling_at_transition = rigs[1].observed.delivered();
    // More than one pool depth of frames on the readback path proves its
    // slots are reclaimed rather than leaked, while the sibling renders on.
    wait_until(
        "viewport 0 to recycle its readback slots while viewport 1 keeps rendering",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs[0].observed.delivered() > delivered_at_transition + SLOTS
                && rigs[1].observed.delivered() >= sibling_at_transition + 2
        },
    );

    let final_stats = rigs[0]
        .observed
        .latest_stats()
        .unwrap_or_else(|| panic!("viewport 0 emitted no stats after the rejection"));
    assert_eq!(final_stats.present_mode, PresentMode::Readback);
    assert!(
        final_stats.readback_bytes > 0,
        "a readback target reports its CPU copy: {final_stats:?}"
    );
    assert_eq!(final_stats.target, final_size);
    assert_eq!(final_stats.target_bytes, final_texels * 4);
    assert!(
        final_stats.pool_in_flight <= final_stats.pool_slots,
        "the readback pool leaked a slot: {final_stats:?}"
    );
    assert_eq!(
        domain.current_generation(),
        generation_before,
        "rejecting DMA-BUF must not destroy the shared device"
    );
    assert_stats_bounded(&rigs, 1);
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.observed.errors().is_empty(),
            "viewport {index} reported an unexpected error: {:?}",
            rig.observed.errors()
        );
    }
    assert!(
        rigs[1]
            .observed
            .deliveries()
            .iter()
            .all(|record| record.generation == 1),
        "viewport 1 stayed on generation 1 throughout"
    );

    wait_for_shutdown(&rigs);
}

#[test]
fn dmabuf_wraparound_resize_storm_and_recovery_keep_slots_bounded() {
    let initial = PhysicalSize::new(32, 24);
    let final_size = PhysicalSize::new(26, 18);
    let domain = stress_domain(None);
    let rigs: Vec<ViewportRig> = (0..2)
        .map(|_| {
            let counters = Arc::new(SceneCounters::default());
            let observed = Arc::new(ViewObservation::default());
            ViewportRig::spawn(
                &domain,
                StressScene::new(counters.clone()),
                counters,
                observed,
                true,
            )
        })
        .collect();
    for rig in &rigs {
        rig.handle.resize(initial);
        rig.handle.set_continuous(true);
    }

    let mut now = 10.10_f64;
    wait_until(
        "the first frames on generation 1",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed.delivered() >= 2
                    && rig
                        .observed
                        .latest_stats()
                        .is_some_and(|stats| stats.generation == 1)
            })
        },
    );

    // A rapid non-square resize burst alternating between the two viewports.
    let burst = [
        PhysicalSize::new(30, 18),
        PhysicalSize::new(18, 26),
        PhysicalSize::new(40, 20),
        PhysicalSize::new(24, 30),
    ];
    for (step, size) in burst.iter().enumerate() {
        rigs[step % rigs.len()].handle.resize(*size);
        tick_clock(&domain, &mut now);
        if step % 2 == 1 {
            tick_clock(&domain, &mut now);
        }
        thread::sleep(Duration::from_millis(1));
    }

    // A 0x0 pause: both viewports stop rendering once their in-flight frames
    // drain, without panicking or changing their pools.
    let skipped_before: Vec<u64> = rigs
        .iter()
        .map(|rig| {
            rig.observed
                .latest_stats()
                .map_or(0, |stats| stats.skipped_invisible)
        })
        .collect();
    for rig in &rigs {
        rig.handle.resize(PhysicalSize::new(0, 0));
    }
    wait_until(
        "both viewports to observe the zero-sized pause",
        Duration::from_secs(20),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().zip(&skipped_before).all(|(rig, before)| {
                rig.observed.latest_stats().is_some_and(|stats| {
                    stats.skipped_invisible > *before && stats.pool_in_flight == 0
                })
            })
        },
    );
    let paused_deliveries: Vec<usize> = rigs.iter().map(|rig| rig.observed.delivered()).collect();
    for _ in 0..6 {
        tick_clock(&domain, &mut now);
        thread::sleep(Duration::from_millis(2));
    }
    let after_pause: Vec<usize> = rigs.iter().map(|rig| rig.observed.delivered()).collect();
    assert_eq!(
        after_pause, paused_deliveries,
        "a 0x0 viewport renders nothing"
    );

    // Restore non-square extents and drive more than a full wraparound of the
    // three-slot pool while the presenter retains each newest delivery.
    for rig in &rigs {
        rig.handle.resize(PhysicalSize::new(44, 28));
    }
    wait_until(
        "more than twelve delivered frames per viewport",
        Duration::from_secs(30),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed.delivered() > 12
                    && rig.observed.retained_replaced.load(Ordering::SeqCst) >= 12
            })
        },
    );
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.observed.errors().is_empty(),
            "viewport {index} reported an error before the forced loss: {:?}",
            rig.observed.errors()
        );
        assert!(
            rig.observed.retained_replaced.load(Ordering::SeqCst) >= 12,
            "viewport {index} did not replace its retained deliveries"
        );
    }

    // Force a device loss: both viewports must rebuild on generation 2 and
    // keep satisfying the slot bound across the restart.
    assert!(domain.force_device_lost(), "a live device to destroy");
    wait_until(
        "both viewports to recover on generation 2",
        Duration::from_secs(30),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed
                    .deliveries()
                    .iter()
                    .any(|record| record.generation >= 2)
                    && rig
                        .observed
                        .latest_stats()
                        .is_some_and(|stats| stats.generation >= 2)
            })
        },
    );
    assert_eq!(domain.current_generation(), 2);

    // Rapid resizes after recovery including a final non-square extent;
    // both viewports must settle on it at the recovered generation.
    let post_recovery = [
        PhysicalSize::new(32, 20),
        PhysicalSize::new(20, 28),
        final_size,
    ];
    for (step, size) in post_recovery.iter().enumerate() {
        rigs[step % rigs.len()].handle.resize(*size);
        tick_clock(&domain, &mut now);
    }
    for rig in &rigs {
        rig.handle.resize(final_size);
    }
    wait_until(
        "both viewports to render the final extent on the recovered device",
        Duration::from_secs(30),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed
                    .deliveries()
                    .last()
                    .is_some_and(|record| record.generation >= 2 && record.size == final_size)
                    && rig.observed.latest_stats().is_some_and(|stats| {
                        stats.generation >= 2
                            && stats.target == final_size
                            && stats.pool_slots == SLOTS as u32
                            && stats.pool_in_flight <= stats.pool_slots
                    })
            })
        },
    );

    assert_stats_bounded(&rigs, 2);
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.observed
                .errors()
                .iter()
                .all(|error| error.code == codes::DEVICE_LOST),
            "viewport {index} reported an unexpected error: {:?}",
            rig.observed.errors()
        );
        assert!(
            rig.scene.setups.load(Ordering::SeqCst) >= 2,
            "viewport {index} did not rebuild its scene after the loss"
        );
        assert!(
            rig.scene.teardowns.load(Ordering::SeqCst) >= 1,
            "viewport {index} did not tear down the lost generation"
        );
        assert!(
            !rig.scene.dropped.load(Ordering::SeqCst),
            "viewport {index}'s scene dropped during the storm"
        );
    }

    wait_for_shutdown(&rigs);
    for (index, rig) in rigs.iter().enumerate() {
        let retained = lock(&rig.observed.retained).take();
        let Some(delivery) = retained else {
            panic!("viewport {index} retained no final delivery");
        };
        assert_eq!(
            delivery.generation(),
            domain.current_generation(),
            "viewport {index}'s retained delivery belonged to a superseded generation"
        );
        drop(delivery);
    }
}

#[test]
#[ignore = "extended soak test; run with --ignored"]
fn linux_dmabuf_extended_soak() {
    let initial = PhysicalSize::new(48, 36);
    let domain = stress_domain(Some(CACHE_BUDGET));
    let mut rigs = Vec::with_capacity(SOAK_VIEWPORTS);
    let mut high_waters = Vec::with_capacity(SOAK_VIEWPORTS);
    for viewport in 0..SOAK_VIEWPORTS {
        let counters = Arc::new(SceneCounters::default());
        let observed = Arc::new(ViewObservation::default());
        let high_water = Arc::new(AtomicU64::new(0));
        high_waters.push(high_water.clone());
        let scene = StressScene::with_churn(counters.clone(), viewport, high_water);
        rigs.push(ViewportRig::spawn(&domain, scene, counters, observed, true));
    }
    for rig in &rigs {
        rig.handle.resize(initial);
        rig.handle.set_continuous(true);
    }

    let mut now = 20.10_f64;
    wait_until(
        "every soak viewport to render on generation 1",
        Duration::from_secs(30),
        || {
            tick_clock(&domain, &mut now);
            rigs.iter().all(|rig| {
                rig.observed.delivered() >= 2
                    && rig
                        .observed
                        .latest_stats()
                        .is_some_and(|stats| stats.generation == 1)
            })
        },
    );

    let sizes = [(48, 36), (36, 48), (60, 32), (40, 40)];
    let mut losses = 0_u64;
    for step in 0..SOAK_TICKS {
        tick_clock(&domain, &mut now);
        if step % 5 == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        if step > 0 && step % 47 == 0 {
            let index = (step / 47) as usize % SOAK_VIEWPORTS;
            let (width, height) = sizes[(step / 47) as usize % sizes.len()];
            rigs[index].handle.resize(PhysicalSize::new(width, height));
        }
        if (step == 60 || step == 140) && domain.force_device_lost() {
            losses += 1;
            let generation = 1 + losses;
            wait_until(
                &format!("every soak viewport on generation {generation}"),
                Duration::from_secs(30),
                || {
                    tick_clock(&domain, &mut now);
                    rigs.iter().all(|rig| {
                        rig.observed
                            .deliveries()
                            .iter()
                            .any(|record| record.generation >= generation)
                            && rig
                                .observed
                                .latest_stats()
                                .is_some_and(|stats| stats.generation >= generation)
                    })
                },
            );
        }
    }

    assert_eq!(losses, 2, "the soak must exercise two device losses");
    assert_eq!(domain.current_generation(), 3);
    assert_stats_bounded(&rigs, 3);
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.scene.renders.load(Ordering::SeqCst) > 0,
            "viewport {index} never rendered"
        );
        assert!(
            rig.scene.setups.load(Ordering::SeqCst) >= 3,
            "viewport {index} did not set up on all three generations"
        );
        assert!(
            rig.scene.teardowns.load(Ordering::SeqCst) >= 2,
            "viewport {index} did not tear down both lost generations"
        );
        assert!(
            high_waters[index].load(Ordering::SeqCst) <= CACHE_BUDGET,
            "viewport {index} saw the cache outgrow its budget"
        );
        for snapshot in rig.observed.stats() {
            assert!(
                snapshot.cache_bytes <= CACHE_BUDGET,
                "viewport {index} reported an unbounded cache: {snapshot:?}"
            );
        }
        assert!(
            rig.observed
                .errors()
                .iter()
                .all(|error| error.code == codes::DEVICE_LOST),
            "viewport {index} reported an unexpected error: {:?}",
            rig.observed.errors()
        );
        assert!(
            rig.observed
                .deliveries()
                .iter()
                .any(|record| record.generation >= 3),
            "viewport {index} did not render after the last loss"
        );
        assert!(
            rig.observed.retained_replaced.load(Ordering::SeqCst) > 0,
            "viewport {index} never replaced a retained delivery"
        );
    }

    wait_for_shutdown(&rigs);
    for (index, rig) in rigs.iter().enumerate() {
        let retained = lock(&rig.observed.retained).take();
        assert!(
            retained.is_some(),
            "viewport {index} retained no final soak delivery"
        );
        drop(retained);
    }
}
