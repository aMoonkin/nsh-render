//! The clock worker tests.

use nsh_render_core::{PresentMode, RenderStats};
use serde_json::Value as JsonValue;

use super::support::wait_for;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use crate::*;

/// A scene that draws nothing (the untouched target still presents);
/// the worker's clock behavior is observed through the frame sink, the
/// events and the emitted stats. Updates are counted: an applied update
/// proves the worker has processed every message ordered before it.
struct TestScene {
    updates: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl WgpuScene for TestScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        Ok(())
    }

    fn update(&mut self, _cx: &WgpuContext, _update: RenderUpdate) -> Result<(), RenderError> {
        self.updates.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        _target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        Ok(())
    }
}

impl Drop for TestScene {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// What the worker emitted, split by kind for assertions.
#[derive(Default)]
struct Observed {
    frames: Mutex<Vec<(u64, u64)>>,
    stats: Mutex<Vec<RenderStats>>,
    errors: Mutex<Vec<RenderError>>,
    business: Mutex<Vec<(String, JsonValue)>>,
}

struct Rig {
    domain: WgpuDeviceDomain,
    observed: Arc<Observed>,
    updates: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    handle: WgpuHandle,
}

impl Rig {
    fn frames(&self) -> Vec<(u64, u64)> {
        self.observed
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The latest stats snapshot, if the worker emitted one.
    fn stats(&self) -> Option<RenderStats> {
        self.observed
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied()
    }

    fn errors(&self) -> Vec<RenderError> {
        self.observed
            .errors
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn recovered(&self) -> Vec<JsonValue> {
        self.observed
            .business
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(name, _)| name == "deviceRecovered")
            .map(|(_, data)| data.clone())
            .collect()
    }

    /// Sends one clock tick and — when the worker has demand — waits until
    /// it took it: the next tick reaches a worker that already applied
    /// this one, so the per-tick assertions below never depend on how fast
    /// the machine is, and no tick is folded into an unprocessed one.
    ///
    /// A clean viewport is filtered out by [`WgpuDeviceDomain::tick`], so
    /// there is no turn to wait for: that is the pause-when-clean behavior,
    /// and the injected clock observes it exactly as the display link does.
    fn tick(&self, now: f64) {
        let before = self.handle.progress();
        let needed = self.domain.needs_tick();
        self.domain.tick(now, 1.0 / 120.0);
        if needed {
            wait_for("the worker to take the tick", || {
                self.handle.progress() > before
            });
        }
    }

    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
    }
}

fn spawn_rig(options: WgpuOptions) -> Rig {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..options
    });
    let observed = Arc::new(Observed::default());
    let updates = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |frame| {
            observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((frame.serial(), frame.generation()));
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => observed
                .errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(error),
            RenderEvent::Business { name, data } => observed
                .business
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((name.to_string(), data)),
            RenderEvent::Stats(stats) => observed
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stats),
            _ => {}
        })
    };
    let scene = TestScene {
        updates: updates.clone(),
        dropped: dropped.clone(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    Rig {
        domain,
        observed,
        updates,
        dropped,
        handle,
    }
}

/// Waits for a stats snapshot that saw at least `ticks` ticks.
fn wait_stats(rig: &Rig, ticks: u64) -> RenderStats {
    wait_for(&format!("stats with {ticks} ticks"), || {
        rig.stats().is_some_and(|stats| stats.ticks >= ticks)
    });
    rig.stats().expect("stats observed above")
}

/// The tick the worker starts from: however the first (dirty) frame
/// renders — a platform tick or the stall valve — later assertions are
/// relative to the state once it is in.
fn settled(rig: &Rig) -> RenderStats {
    wait_for("the first frame", || !rig.frames().is_empty());
    rig.stats().expect("a frame emits stats")
}

#[test]
fn stats_report_the_presenter_and_the_pool() {
    let rig = spawn_rig(WgpuOptions::default());
    settled(&rig);
    // The presented frame's snapshot is taken at its completion, with its
    // own slot still counted in flight: one authoritative report per
    // frame.
    let stats = rig
        .observed
        .stats
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .copied()
        .find(|stats| stats.pool_in_flight > 0)
        .expect("the display snapshot reports its slot in flight");
    // On Apple the Metal device presents IOSurfaces; Linux presents a
    // Vulkan DMA-BUF when the device can export one, else CPU readback;
    // the other targets are the CPU readback — never mistaken for
    // zero-copy either way.
    #[cfg(target_vendor = "apple")]
    assert_eq!(stats.present_mode, PresentMode::IoSurface);
    #[cfg(target_os = "linux")]
    {
        assert!(matches!(
            stats.present_mode,
            PresentMode::DmaBuf | PresentMode::Readback
        ));
        if stats.present_mode == PresentMode::DmaBuf {
            assert_eq!(stats.readback_bytes, 0);
        }
    }
    #[cfg(not(any(target_vendor = "apple", target_os = "linux")))]
    assert_eq!(stats.present_mode, PresentMode::Readback);
    assert_eq!(stats.generation, 1);
    assert_eq!(stats.pool_slots, 3);
    assert!(stats.pool_in_flight > 0 && stats.pool_in_flight <= 3);
    rig.shutdown();
}

#[test]
fn a_six_slot_domain_reports_its_pool_depth() {
    // The domain's configured depth must reach the built pool and the stats
    // snapshot that proves which depth the run used.
    let rig = spawn_rig(WgpuOptions {
        slots: 6,
        ..WgpuOptions::default()
    });
    let stats = settled(&rig);
    assert_eq!(stats.pool_slots, 6);
    assert!(stats.pool_in_flight <= 6);
    rig.shutdown();
}

#[test]
fn stats_carry_the_target_size_and_bytes() {
    let rig = spawn_rig(WgpuOptions::default());
    let stats = settled(&rig);
    assert_eq!(stats.target, PhysicalSize::new(64, 64));
    // BGRA8/RGBA8: four bytes per texel.
    assert_eq!(stats.target_bytes, 64 * 64 * 4);
    rig.shutdown();
}

#[test]
fn stats_measure_update_encode_and_present() {
    use std::cell::Cell;

    let rig = spawn_rig(WgpuOptions::default());
    rig.handle.set_continuous(true);
    settled(&rig);
    // Drive the clock past one full diagnostic second: snapshots then
    // carry that window's timings, same semantics as `effective_rate`.
    let now = Cell::new(10.0);
    wait_for("a full diagnostic window of frames", || {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        rig.stats().is_some_and(|stats| {
            stats.encode_ms > 0.0 && stats.present_ms > 0.0 && stats.slot_cycle_ms > 0.0
        })
    });
    // The window that applies an update reports its drain time once it
    // closes; keep ticking until that second elapses.
    rig.handle.update(RenderUpdate::Command {
        name: "touch".into(),
        args: JsonValue::Null,
    });
    wait_for("the update's window to close", || {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        rig.stats().is_some_and(|stats| stats.update_ms > 0.0)
    });
    rig.shutdown();
}

#[test]
fn on_demand_renders_only_dirty_ticks_and_once_per_tick() {
    let rig = spawn_rig(WgpuOptions::default());
    let settled = settled(&rig);
    // Ticks alone render nothing once the worker is clean — and the clean
    // worker is not even sent them.
    wait_for("the viewport to settle clean", || !rig.domain.needs_tick());
    rig.tick(10.0);
    rig.tick(11.0);
    assert_eq!(
        rig.frames().len(),
        1,
        "clean on-demand ticks render nothing"
    );
    // An update marks the worker dirty; the following tick draws it.
    rig.handle.update(RenderUpdate::Command {
        name: "touch".into(),
        args: JsonValue::Null,
    });
    rig.tick(12.0);
    wait_for("the update's frame", || rig.frames().len() == 2);
    // Two updates collapse into one frame for the next tick, and a
    // further tick without an update renders nothing.
    rig.handle.update(RenderUpdate::Command {
        name: "a".into(),
        args: JsonValue::Null,
    });
    rig.handle.update(RenderUpdate::Command {
        name: "b".into(),
        args: JsonValue::Null,
    });
    rig.tick(13.0);
    wait_for("the coalesced frame", || rig.frames().len() == 3);
    rig.tick(14.0);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(rig.frames().len(), 3, "at most one frame per dirty tick");
    // Only the two dirty ticks reached the worker: the clean ticks at 10,
    // 11 and 14 were filtered out before the worker's channel.
    let stats = wait_stats(&rig, settled.ticks + 2);
    assert_eq!(stats.ticks, settled.ticks + 2);
    assert!(stats.rendered >= 3);
    rig.shutdown();
}

#[test]
fn continuous_renders_every_tick_and_stops_when_disabled() {
    let rig = spawn_rig(WgpuOptions::default());
    let settled = settled(&rig);
    rig.handle.set_continuous(true);
    for k in 1..=4 {
        rig.tick(k as f64);
    }
    wait_for("four continuous frames", || {
        rig.stats()
            .is_some_and(|stats| stats.rendered >= settled.rendered + 4)
    });
    let rendered = rig.stats().expect("stats").rendered;
    // Turning continuous off marks the worker dirty once: at most one
    // more frame, then ticks pass without rendering.
    rig.handle.set_continuous(false);
    rig.tick(5.0);
    rig.tick(6.0);
    thread::sleep(Duration::from_millis(30));
    let after = rig.stats().expect("stats").rendered;
    assert!(
        after <= rendered + 1,
        "a disabled continuous worker stops: {rendered} then {after}"
    );
    rig.shutdown();
}

/// Drives a capped viewport through its first frame without waiting for a
/// slow cap's stall valve, sending at most one tick so `settled` matches the
/// worker's live counters with zero unread ticks in the channel.
fn settle_capped(rig: &Rig) -> RenderStats {
    // An applied update proves `establish()` has finished and `generation` is
    // live, so the single tick below is guaranteed to render frame 1.
    let before_updates = rig.updates.load(Ordering::SeqCst);
    rig.handle.update(RenderUpdate::Command {
        name: "ready".into(),
        args: JsonValue::Null,
    });
    wait_for("the worker to establish its generation", || {
        rig.updates.load(Ordering::SeqCst) > before_updates
    });
    if rig.frames().is_empty() {
        rig.tick(1.0);
    }
    wait_for("the first frame", || !rig.frames().is_empty());
    rig.stats().expect("a frame emits stats")
}

/// Waits for a stats snapshot emitted after all `delta` ticks have reached an
/// outcome (rendered or capped), rather than a mid-turn rate-window snapshot
/// emitted by `apply_message` before the final tick renders.
fn wait_capped_stats(rig: &Rig, settled: RenderStats, delta: u64) -> RenderStats {
    let target_ticks = settled.ticks + delta;
    let target_outcomes = settled.rendered + settled.skipped_capped + delta;
    wait_for(&format!("{delta} settled capped ticks"), || {
        rig.stats().is_some_and(|stats| {
            stats.ticks >= target_ticks && stats.rendered + stats.skipped_capped >= target_outcomes
        })
    });
    rig.stats().expect("stats observed above")
}

#[test]
fn the_domain_cap_skips_ticks_sooner_than_it() {
    // A 2 Hz cap puts `stall_after` at 1 s, so GPU contention on a loaded
    // runner never triggers the stall valve mid-test while testing the exact
    // same 2:1 cadence as 60 Hz under 120 Hz ticks.
    let rig = spawn_rig(WgpuOptions {
        frame_rate: Some(2),
        ..Default::default()
    });
    rig.handle.set_continuous(true);
    let settled = settle_capped(&rig);
    // Ticks at 4 Hz under a 2 Hz cap: every other one renders.
    for k in 0..13 {
        rig.tick(10.0 + f64::from(k) * 0.25);
    }
    let stats = wait_capped_stats(&rig, settled, 13);
    assert_eq!(
        stats.skipped_capped,
        settled.skipped_capped + 6,
        "{stats:?}"
    );
    assert_eq!(stats.rendered, settled.rendered + 7, "{stats:?}");
    rig.shutdown();
}

#[test]
fn a_viewports_frame_rate_overrides_the_domain_fallback() {
    // Low rates (1 / 4 / 2 Hz against synthetic 4 Hz ticks) exercise the
    // exact same 1:4, 1:1 and 1:2 cap ratios as 30 / 120 / 60 Hz while
    // keeping `stall_after` at 500 ms–2 s so GPU contention on a loaded
    // machine never fires the stall valve mid-phase.
    let rig = spawn_rig(WgpuOptions {
        frame_rate: Some(1),
        ..Default::default()
    });
    rig.handle.set_continuous(true);
    assert_eq!(rig.domain.max_frame_rate(), Some(1));
    let settled = settle_capped(&rig);
    // The domain fallback (1 Hz) applies to an unconfigured viewport:
    // ticks at 4 Hz render every fourth.
    for k in 0..13 {
        rig.tick(10.0 + f64::from(k) * 0.25);
    }
    let stats = wait_capped_stats(&rig, settled, 13);
    assert_eq!(
        stats.skipped_capped,
        settled.skipped_capped + 9,
        "{stats:?}"
    );
    assert_eq!(stats.rendered, settled.rendered + 4, "{stats:?}");
    // The viewport's own cap (4 Hz) overrides the domain fallback.
    rig.handle.set_frame_rate(Some(4));
    assert_eq!(rig.domain.max_frame_rate(), Some(4));
    let settled = stats;
    for k in 0..6 {
        rig.tick(20.0 + f64::from(k) * 0.25);
    }
    let stats = wait_capped_stats(&rig, settled, 6);
    assert_eq!(stats.skipped_capped, settled.skipped_capped, "{stats:?}");
    assert_eq!(stats.rendered, settled.rendered + 6, "{stats:?}");
    // A stricter per-viewport cap (2 Hz) replaces the looser override too.
    rig.handle.set_frame_rate(Some(2));
    assert_eq!(rig.domain.max_frame_rate(), Some(2));
    let settled = stats;
    for k in 0..7 {
        rig.tick(30.0 + f64::from(k) * 0.25);
    }
    let stats = wait_capped_stats(&rig, settled, 7);
    assert_eq!(
        stats.skipped_capped,
        settled.skipped_capped + 3,
        "{stats:?}"
    );
    assert_eq!(stats.rendered, settled.rendered + 4, "{stats:?}");
    // Removing the prop returns to the domain fallback.
    rig.handle.set_frame_rate(None);
    assert_eq!(rig.domain.max_frame_rate(), Some(1));
    rig.shutdown();
}

#[test]
fn invisible_and_zero_sized_viewports_render_nothing() {
    let rig = spawn_rig(WgpuOptions::default());
    rig.handle.set_continuous(true);
    let settled = settled(&rig);
    // An update is ordered after `Visible(false)` on the worker's
    // channel: once it is applied the worker is hidden — no ticks (the
    // domain gates them), no stall valve, no frames.
    rig.handle.set_visible(false);
    rig.handle.update(RenderUpdate::Command {
        name: "hidden".into(),
        args: JsonValue::Null,
    });
    wait_for("the hidden state applied", || {
        rig.updates.load(Ordering::SeqCst) == 1
    });
    let frozen = rig.frames().len();
    rig.domain.tick(100.0, 1.0 / 120.0);
    rig.domain.tick(101.0, 1.0 / 120.0);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(rig.frames().len(), frozen, "hidden: no new frames");
    // Showing again marks the worker dirty: the first tick renders.
    rig.handle.set_visible(true);
    rig.tick(102.0);
    wait_for("the first frame after showing again", || {
        rig.frames().len() == frozen + 1
    });
    let stats = wait_stats(&rig, settled.ticks + 1);
    assert_eq!(
        stats.ticks,
        settled.ticks + 1,
        "the hidden phase's ticks never arrived: {stats:?}"
    );
    // A zero-sized viewport receives ticks but renders nothing. The
    // skips emit no stats themselves; they surface in the snapshot the
    // next render emits.
    rig.handle.resize(PhysicalSize::new(0, 0));
    rig.tick(103.0);
    rig.tick(104.0);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(rig.frames().len(), frozen + 1, "zero-sized: no frames");
    rig.handle.resize(PhysicalSize::new(64, 64));
    rig.tick(105.0);
    wait_for("rendering resumes at a real size", || {
        rig.frames().len() == frozen + 2
    });
    let stats = wait_stats(&rig, stats.ticks + 3);
    assert!(
        stats.skipped_invisible >= 2,
        "zero-sized ticks are counted: {stats:?}"
    );
    rig.shutdown();
}

#[test]
fn several_links_callbacks_in_one_vsync_fan_out_once_with_one_timestamp() {
    // Two viewports (workers) on one shared device domain.
    let first = spawn_rig(WgpuOptions::default());
    let domain = first.domain.clone();
    let second = spawn_rig_on(&domain);
    let settled_first = settled(&first);
    let settled_second = settled(&second);
    // Two display links reporting the same vsync (one timestamp) are
    // one tick; a stale callback (an older timestamp) is dropped too. Both
    // viewports are clean, so none of these reach a worker at all.
    wait_for("both viewports clean", || !domain.needs_tick());
    domain.tick(42.0, 1.0 / 60.0);
    domain.tick(42.0, 1.0 / 60.0);
    domain.tick(41.0, 1.0 / 60.0);
    // Both were clean: nothing renders, so count via a dirty frame each.
    first.handle.update(RenderUpdate::Command {
        name: "a".into(),
        args: JsonValue::Null,
    });
    second.handle.update(RenderUpdate::Command {
        name: "b".into(),
        args: JsonValue::Null,
    });
    domain.tick(43.0, 1.0 / 60.0);
    domain.tick(43.0, 1.0 / 60.0);
    wait_for("both viewports' frames", || {
        first.frames().len() >= 2 && second.frames().len() >= 2
    });
    // Only the 43.0 vsync reached them (the clean 42.0 callbacks were
    // filtered): one tick each, fanned out once.
    let first_stats = wait_stats(&first, settled_first.ticks + 1);
    let second_stats = wait_stats(&second, settled_second.ticks + 1);
    assert_eq!(
        first_stats.ticks,
        settled_first.ticks + 1,
        "{first_stats:?}"
    );
    assert_eq!(
        second_stats.ticks,
        settled_second.ticks + 1,
        "{second_stats:?}"
    );
    assert_eq!(first_stats.tick_timestamp, 43.0);
    assert_eq!(second_stats.tick_timestamp, 43.0);
    assert_eq!(first_stats.tick_interval, second_stats.tick_interval);
    first.shutdown();
    second.shutdown();
}

/// `spawn_rig` on an existing domain, for multi-viewport tests.
fn spawn_rig_on(domain: &WgpuDeviceDomain) -> Rig {
    let observed = Arc::new(Observed::default());
    let updates = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |frame| {
            observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((frame.serial(), frame.generation()));
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => observed
                .errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(error),
            RenderEvent::Business { name, data } => observed
                .business
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((name.to_string(), data)),
            RenderEvent::Stats(stats) => observed
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stats),
            _ => {}
        })
    };
    let scene = TestScene {
        updates: updates.clone(),
        dropped: dropped.clone(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    Rig {
        domain: domain.clone(),
        observed,
        updates,
        dropped,
        handle,
    }
}

#[test]
fn a_shut_down_viewport_leaves_the_clock_and_the_rate_aggregate() {
    let rig = spawn_rig(WgpuOptions::default());
    rig.handle.set_frame_rate(Some(90));
    assert_eq!(rig.domain.max_frame_rate(), Some(90));
    let changes = Arc::new(AtomicUsize::new(0));
    let listener = {
        let changes = changes.clone();
        Arc::new(move || {
            changes.fetch_add(1, Ordering::SeqCst);
        })
    };
    let listener_id = rig.domain.add_frame_rate_listener(listener);
    let before = changes.load(Ordering::SeqCst);
    rig.shutdown();
    // The closed viewport no longer votes on the aggregate cap, and the
    // platform's listener learns about the recomputation.
    assert_eq!(rig.domain.max_frame_rate(), None);
    assert!(!rig.domain.needs_tick());
    wait_for("the rate listener", || {
        changes.load(Ordering::SeqCst) > before
    });
    rig.domain.remove_frame_rate_listener(listener_id);
}

#[test]
fn wake_reaches_an_invisible_worker_and_recovers_it() {
    let rig = spawn_rig(WgpuOptions::default());
    rig.handle.set_continuous(true);
    settled(&rig);
    // Ordered after `Visible(false)`: once the update is applied the
    // worker is hidden, so no frames can arrive from here on.
    rig.handle.set_visible(false);
    rig.handle.update(RenderUpdate::Command {
        name: "hidden".into(),
        args: JsonValue::Null,
    });
    wait_for("the hidden state applied", || {
        rig.updates.load(Ordering::SeqCst) == 1
    });
    let frozen = rig.frames().len();
    assert!(rig.domain.force_device_lost());
    // The hidden worker wakes, notices the loss and recovers: the cause
    // is one error event, then deviceRecovered — and still no frames.
    wait_for("the loss reported", || {
        rig.errors()
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST")
    });
    wait_for("recovery while hidden", || !rig.recovered().is_empty());
    thread::sleep(Duration::from_millis(100));
    assert_eq!(
        rig.frames().len(),
        frozen,
        "a hidden viewport renders nothing"
    );
    // Showing again draws on the new generation at the first tick.
    rig.handle.set_visible(true);
    rig.tick(200.0);
    wait_for("a frame of the new generation", || {
        rig.frames().iter().any(|&(_, generation)| generation == 2)
    });
    rig.shutdown();
}

#[test]
fn the_stall_valve_renders_a_dirty_worker_without_ticks() {
    let rig = spawn_rig(WgpuOptions::default());
    // No clock at all: the first (dirty) frame still renders, after
    // about the stall deadline.
    wait_for("the first frame without any tick", || {
        !rig.frames().is_empty()
    });
    // A clean on-demand worker then sleeps: no valve, no frames.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(rig.frames().len(), 1, "a clean worker stays asleep");
    // A new update re-arms the valve: rendered without a tick.
    rig.handle.update(RenderUpdate::Command {
        name: "touch".into(),
        args: JsonValue::Null,
    });
    wait_for("the valve's frame", || rig.frames().len() == 2);
    rig.shutdown();
}

/// A scene whose `setup` blocks until `gate` opens, so a test can fill the
/// bounded update channel with the worker not draining anything.
struct GatedScene {
    updates: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    gate: Arc<AtomicBool>,
    entered: Arc<AtomicBool>,
}

impl WgpuScene for GatedScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        self.entered.store(true, Ordering::SeqCst);
        while !self.gate.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    fn update(&mut self, _cx: &WgpuContext, _update: RenderUpdate) -> Result<(), RenderError> {
        self.updates.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        _target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        Ok(())
    }
}

impl Drop for GatedScene {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

/// A rig whose worker is parked in `setup`: the returned gate opens it and
/// `entered` reports that it is parked.
fn spawn_gated_rig(capacity: usize) -> (Rig, Arc<AtomicBool>, Arc<AtomicBool>) {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        update_capacity: capacity,
        ..Default::default()
    });
    let observed = Arc::new(Observed::default());
    let updates = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicBool::new(false));
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |frame| {
            observed
                .frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((frame.serial(), frame.generation()));
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => observed
                .errors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(error),
            RenderEvent::Stats(stats) => observed
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stats),
            _ => {}
        })
    };
    let scene = GatedScene {
        updates: updates.clone(),
        dropped: dropped.clone(),
        gate: gate.clone(),
        entered: entered.clone(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    (
        Rig {
            domain,
            observed,
            updates,
            dropped,
            handle,
        },
        gate,
        entered,
    )
}

/// A burst of updates that fills the small channel while the worker is
/// parked in `setup` (the first generation's wake already takes one slot).
fn fill_channel(rig: &Rig) {
    for _ in 0..4 {
        rig.handle.update(RenderUpdate::Command {
            name: "fill".into(),
            args: JsonValue::Null,
        });
    }
}

#[test]
fn shutdown_survives_a_full_update_channel() {
    let (rig, gate, entered) = spawn_gated_rig(2);
    wait_for("the gated setup", || entered.load(Ordering::SeqCst));
    fill_channel(&rig);
    // The channel is full, so the wake may not fit; the flag must still
    // stop the worker once it leaves setup.
    rig.handle.shutdown();
    gate.store(true, Ordering::Release);
    wait_for("worker shutdown with a full channel", || {
        rig.dropped.load(Ordering::SeqCst)
    });
}

#[test]
fn visibility_is_shared_with_the_clock_through_a_full_channel() {
    let (rig, gate, entered) = spawn_gated_rig(2);
    wait_for("the gated setup", || entered.load(Ordering::SeqCst));
    fill_channel(&rig);
    // Control state is not a channel message: hiding now reaches the clock
    // and the worker even though the update channel is full.
    rig.handle.set_visible(false);
    gate.store(true, Ordering::Release);
    wait_for("the queued update drained", || {
        rig.updates.load(Ordering::SeqCst) >= 1
    });
    let frozen = rig.frames().len();
    rig.domain.tick(1.0, 1.0 / 120.0);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(
        rig.frames().len(),
        frozen,
        "a hidden viewport renders nothing"
    );
    rig.handle.set_visible(true);
    rig.tick(2.0);
    wait_for("the first frame after showing", || {
        rig.frames().len() > frozen
    });
    rig.shutdown();
}

#[test]
fn the_frame_rate_reaches_domain_and_worker_through_a_full_channel() {
    let (rig, gate, entered) = spawn_gated_rig(2);
    wait_for("the gated setup", || entered.load(Ordering::SeqCst));
    fill_channel(&rig);
    rig.handle.set_frame_rate(Some(42));
    rig.handle.set_continuous(true);
    assert_eq!(rig.domain.max_frame_rate(), Some(42));
    gate.store(true, Ordering::Release);
    wait_for("the queued update drained", || {
        rig.updates.load(Ordering::SeqCst) >= 1
    });
    // The worker's cap is visible in its statistics: two ticks sooner than
    // the cap render once, and a later one carries the skip count.
    rig.tick(10.0);
    rig.tick(10.001);
    rig.tick(10.1);
    wait_for("a capped tick was counted", || {
        rig.stats().is_some_and(|stats| stats.skipped_capped >= 1)
    });
    rig.shutdown();
}
