//! Pause-when-clean: a clean viewport stops receiving ticks, and every
//! transition that owes work wakes the clock again.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use nsh_render_core::{PhysicalSize, RenderStats};
use nsh_render_runtime::{ReadbackRequest, ReadbackResult};
use serde_json::Value as JsonValue;

use super::support::wait_for;
use crate::*;

/// A scene that renders nothing and issues one tiny readback on its first
/// frame, so the test covers a readback completion waking an otherwise
/// idle worker.
struct DemandScene {
    texture: Option<wgpu::Texture>,
    requested: bool,
    readbacks: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl WgpuScene for DemandScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        self.texture = Some(cx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("demand test readback"),
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        }));
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        if !self.requested
            && let Some(texture) = &self.texture
        {
            self.requested = true;
            target.readback(
                texture,
                ReadbackRequest {
                    request: 1,
                    origin: [0, 0],
                    size: PhysicalSize::new(1, 1),
                },
            );
        }
        Ok(())
    }

    fn readback(&mut self, _cx: &WgpuContext, _result: ReadbackResult) {
        self.readbacks.fetch_add(1, Ordering::AcqRel);
    }
}

impl Drop for DemandScene {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Observed {
    frames: Mutex<Vec<(u64, u64)>>,
    stats: Mutex<Vec<RenderStats>>,
    recovered: AtomicUsize,
    wakes: AtomicUsize,
}

struct Rig {
    domain: WgpuDeviceDomain,
    handle: WgpuHandle,
    observed: Arc<Observed>,
    readbacks: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
}

impl Rig {
    fn frames(&self) -> usize {
        self.observed
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn stats(&self) -> Option<RenderStats> {
        self.observed
            .stats
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .copied()
    }

    fn wakes(&self) -> usize {
        self.observed.wakes.load(Ordering::Acquire)
    }

    /// Injects one display-link callback. A clean viewport is filtered out
    /// by the domain, exactly as a paused link would never call in.
    fn tick(&self, now: f64) {
        self.domain.tick(now, 1.0 / 120.0);
    }

    /// Waits until the worker owes nothing and no frame is still landing.
    /// The settle lets an in-flight completion land, so the "no tick, no
    /// turn" assertion below cannot race a completion callback.
    fn wait_clean(&self) {
        wait_for("the viewport to settle clean", || !self.domain.needs_tick());
        thread::sleep(Duration::from_millis(40));
        wait_for("the completion to settle clean", || {
            !self.domain.needs_tick()
        });
    }

    fn wait_frames(&self, count: usize) {
        wait_for(&format!("{count} frames"), || self.frames() >= count);
    }

    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
    }
}

fn spawn() -> Rig {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..Default::default()
    });
    let observed = Arc::new(Observed::default());
    let readbacks = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    domain.add_wake_listener({
        let observed = observed.clone();
        Arc::new(move || {
            observed.wakes.fetch_add(1, Ordering::AcqRel);
        })
    });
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
            RenderEvent::Stats(stats) => observed
                .stats
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stats),
            RenderEvent::Business { name, .. } if &*name == "deviceRecovered" => {
                observed.recovered.fetch_add(1, Ordering::AcqRel);
            }
            _ => {}
        })
    };
    let scene = DemandScene {
        texture: None,
        requested: false,
        readbacks: readbacks.clone(),
        dropped: dropped.clone(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    Rig {
        domain,
        handle,
        observed,
        readbacks,
        dropped,
    }
}

#[test]
fn control_only_demand_wakes_a_worker_with_no_platform_clock() {
    // No tick is injected anywhere in this test: each control change must
    // reach a blocked worker on its own, arm the stall valve and draw the
    // owed frame.
    let rig = spawn();
    rig.wait_frames(2);
    wait_for("the readback result", || {
        rig.readbacks.load(Ordering::Acquire) >= 1
    });
    rig.wait_clean();

    // A resize from idle reaches the worker without a display link.
    let mut frames = rig.frames();
    rig.handle.resize(PhysicalSize::new(32, 32));
    rig.wait_frames(frames + 1);
    wait_for("the pool rebuilt at the new extent", || {
        rig.stats()
            .is_some_and(|stats| stats.target == PhysicalSize::new(32, 32))
    });
    rig.wait_clean();
    frames = rig.frames();

    // A scale change from idle draws once at the new factor.
    rig.handle.set_scale_factor(1.5);
    rig.wait_frames(frames + 1);
    rig.wait_clean();
    frames = rig.frames();

    // An idle render-scale change is seen by `sync_control` (the handle
    // sends only the wake, not a dirty request) and draws exactly one
    // frame carrying the new value.
    rig.handle.set_render_scale(0.5);
    rig.wait_frames(frames + 1);
    wait_for("the new render scale in the snapshot", || {
        rig.stats().is_some_and(|stats| stats.render_scale == 0.5)
    });
    rig.wait_clean();
    assert_eq!(
        rig.frames(),
        frames + 1,
        "an idle render-scale change draws exactly one frame"
    );

    // Hiding and showing again wakes the worker, and continuous mode asks
    // for a frame at once.
    rig.handle.set_visible(false);
    let before_show = rig.frames();
    rig.handle.set_visible(true);
    rig.wait_frames(before_show + 1);
    rig.wait_clean();
    frames = rig.frames();
    rig.handle.set_continuous(true);
    rig.wait_frames(frames + 1);
    rig.handle.set_continuous(false);
    rig.wait_clean();

    rig.shutdown();
}

#[test]
fn a_clean_viewport_stops_receiving_ticks_and_wakes_on_every_dirty_transition() {
    let rig = spawn();
    // The first frame is owed (the stall valve draws it without a clock);
    // the readback it records keeps the viewport ticking until its result
    // is delivered, and the completion itself wakes the worker to draw the
    // scene's response — no injected tick anywhere in this phase.
    rig.wait_frames(2);
    wait_for("the readback result", || {
        rig.readbacks.load(Ordering::Acquire) >= 1
    });
    rig.wait_clean();
    let mut frames = rig.frames();

    // A tick to a clean viewport is filtered before the worker: no turn,
    // no frame, no tick counter.
    let progress = rig.handle.progress();
    rig.tick(10.0);
    thread::sleep(Duration::from_millis(40));
    assert_eq!(
        rig.handle.progress(),
        progress,
        "a clean viewport receives no tick"
    );
    assert_eq!(rig.frames(), frames);

    // A business update marks the view dirty from the application's
    // thread: the wake listener fires at once and the next tick draws.
    let wakes = rig.wakes();
    rig.handle.update(RenderUpdate::Command {
        name: "touch".into(),
        args: JsonValue::Null,
    });
    assert!(rig.wakes() > wakes, "an update wakes the clock");
    assert!(rig.domain.needs_tick());
    rig.tick(11.0);
    wait_for("the update's frame", || rig.frames() > frames);
    frames = rig.frames();
    rig.wait_clean();

    // A resize wakes the clock and draws at the new extent.
    let wakes = rig.wakes();
    rig.handle.resize(PhysicalSize::new(32, 32));
    assert!(rig.wakes() > wakes, "a resize wakes the clock");
    assert!(rig.domain.needs_tick());
    rig.tick(12.0);
    wait_for("the resized frame", || rig.frames() > frames);
    frames = rig.frames();
    wait_for("the pool rebuilt at the new extent", || {
        rig.stats()
            .is_some_and(|stats| stats.target == PhysicalSize::new(32, 32))
    });
    rig.wait_clean();

    // A scale change wakes the clock and draws once.
    let wakes = rig.wakes();
    rig.handle.set_scale_factor(2.0);
    assert!(rig.wakes() > wakes, "a scale change wakes the clock");
    assert!(rig.domain.needs_tick());
    rig.tick(13.0);
    wait_for("the rescaled frame", || rig.frames() > frames);
    frames = rig.frames();
    rig.wait_clean();

    // Switching continuous on wakes the clock and keeps it ticking;
    // switching it off lets one more turn settle the worker to clean.
    let wakes = rig.wakes();
    rig.handle.set_continuous(true);
    assert!(rig.wakes() > wakes, "continuous mode wakes the clock");
    assert!(rig.domain.needs_tick());
    rig.tick(14.0);
    wait_for("the continuous frame", || rig.frames() > frames);
    rig.handle.set_continuous(false);
    rig.tick(15.0);
    wait_for("continuous-off settles clean", || !rig.domain.needs_tick());

    // A device recovery publishes demand again: the hidden-to-visible
    // equivalent of a worker that rebuilds its generation while idle.
    // Check the monotonic wake counter rather than polling `needs_tick()`
    // after recovery, because once the recovery backoff elapses past
    // `STALL_AFTER` the stall valve can draw the recovered frame and settle
    // back to clean before the test thread polls `needs_tick()`.
    let wakes = rig.wakes();
    assert!(rig.domain.force_device_lost());
    wait_for("the recovery", || {
        rig.observed.recovered.load(Ordering::Acquire) >= 1
    });
    wait_for("recovery to wake the clock", || rig.wakes() > wakes);
    rig.tick(16.0);
    wait_for("a frame of the recovered generation", || {
        rig.observed
            .frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|&(_, generation)| generation == 2)
    });

    rig.shutdown();
}
