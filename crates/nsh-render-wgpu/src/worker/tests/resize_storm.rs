//! Resize-storm tests.
//!
//! Rapid `resize`, scale-factor and render-scale changes interleave with
//! ticks and with the per-frame texel readback a pick uses. The worker must
//! survive the pool churn without panicking or leaking a frame, every
//! intermediate extent must stay inside the pool's slot budget, and the
//! final settled extent must be the one the application asked for last.

use std::{thread, time::Duration};

use nsh_render_core::PhysicalSize;
use serde_json::json;

use nsh_render_core::RenderUpdate;

use super::support::{software_domain, spawn_on, wait_for};

use std::sync::Arc;

use crate::*;

/// The final extent the storm settles on.
const FINAL: PhysicalSize = PhysicalSize {
    width: 96,
    height: 64,
};

#[test]
fn rapid_resize_scale_and_pick_readbacks_settle_cleanly() {
    let domain = software_domain(WgpuOptions {
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(20),
        },
        ..Default::default()
    });
    let shared = Arc::new(super::support::SharedCacheCounter::default());
    let rig = spawn_on(&domain, shared);
    rig.handle.resize(PhysicalSize::new(64, 64));
    rig.handle.set_continuous(true);
    rig.wait_frames(1);

    // The storm: each step changes the target extent, the display scale and
    // the render scale, then ticks; the scene records one pick-like readback
    // per frame. Sizes chosen to force pool rebuilds without ever asking for
    // an empty or oversized target.
    let sizes = [
        PhysicalSize::new(17, 13),
        PhysicalSize::new(64, 64),
        PhysicalSize::new(101, 7),
        PhysicalSize::new(32, 48),
        PhysicalSize::new(4, 4),
        PhysicalSize::new(128, 96),
        PhysicalSize::new(1, 1),
        PhysicalSize::new(64, 32),
    ];
    let scales = [1.0_f32, 1.25, 2.0, 0.5];
    let render_scales = [1.0_f32, 0.5, 2.0, 0.25];
    for step in 0..48_usize {
        rig.handle.resize(sizes[step % sizes.len()]);
        rig.handle.set_scale_factor(scales[step % scales.len()]);
        rig.handle
            .set_render_scale(render_scales[step % render_scales.len()]);
        if step % 7 == 0 {
            rig.handle.update(RenderUpdate::Command {
                name: "storm".into(),
                args: json!(step),
            });
        }
        domain.tick(40.0 + step as f64 / 120.0, 1.0 / 120.0);
        if step % 5 == 0 {
            thread::sleep(Duration::from_millis(2));
        }
    }

    // A zero-sized phase: the worker must skip rendering, not panic on an
    // empty target, and recover when the extent returns.
    rig.handle.resize(PhysicalSize::new(0, 0));
    for step in 0..3 {
        domain.tick(50.0 + step as f64 / 120.0, 1.0 / 120.0);
    }
    thread::sleep(Duration::from_millis(40));

    // Settle on the final extent and scale.
    rig.handle.resize(FINAL);
    rig.handle.set_scale_factor(2.0);
    rig.handle.set_render_scale(1.0);
    let final_bytes = u64::from(FINAL.width) * u64::from(FINAL.height) * 4;
    let mut now = 55.0_f64;
    let settle = std::time::Instant::now() + Duration::from_secs(15);
    while !rig
        .stats()
        .is_some_and(|stats| stats.target == FINAL && stats.target_bytes == final_bytes)
    {
        now += 1.0 / 120.0;
        domain.tick(now, 1.0 / 120.0);
        thread::sleep(Duration::from_millis(2));
        assert!(
            std::time::Instant::now() < settle,
            "the pool never rebuilt at the final extent; last stats: {:?}",
            rig.stats()
        );
    }
    wait_for("pick-like readbacks to come back", || {
        rig.state
            .readbacks
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    });

    // Every observed snapshot stayed inside the pool's slot budget, and the
    // scene only ever saw the current generation's readbacks.
    let observed = rig
        .observed
        .stats
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    assert!(!observed.is_empty(), "the storm rendered no frame");
    for stats in observed.iter() {
        assert_eq!(stats.pool_slots, TARGET_SLOTS as u32, "{stats:?}");
        assert!(
            stats.pool_in_flight <= stats.pool_slots,
            "in-flight slots exceeded the pool: {stats:?}"
        );
    }
    drop(observed);
    assert_eq!(
        rig.state
            .last_readback_generation
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a readback of a superseded generation reached the scene"
    );
    assert!(
        rig.errors().is_empty(),
        "the resize storm reported {:?}",
        rig.errors()
    );

    // Hiding the viewport stops the render/readback cycle (a delivered
    // readback marks the scene dirty, so a visible scene would owe a new
    // frame). The copies still in flight now drain through their map
    // callbacks' wakes; the count must stop growing.
    rig.handle.set_visible(false);
    rig.handle.set_continuous(false);
    let mut last = rig
        .state
        .readbacks
        .load(std::sync::atomic::Ordering::SeqCst);
    let mut stable_since = std::time::Instant::now();
    let drain_deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        thread::sleep(Duration::from_millis(20));
        let current = rig
            .state
            .readbacks
            .load(std::sync::atomic::Ordering::SeqCst);
        if current == last {
            if stable_since.elapsed() >= Duration::from_millis(200) {
                break;
            }
        } else {
            last = current;
            stable_since = std::time::Instant::now();
        }
        assert!(
            std::time::Instant::now() < drain_deadline,
            "the readback pipeline never drained"
        );
    }
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
}
