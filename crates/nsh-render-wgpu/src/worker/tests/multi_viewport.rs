//! Multi-viewport stress tests.
//!
//! Four viewports share one [`WgpuDeviceDomain`]: one adapter, one device,
//! one queue and one revisioned resource cache. Each viewport keeps its own
//! frame-rate cap, render scale, visibility and reset target. Destroying one
//! leaves the other three untouched, and a domain-wide device loss recovers
//! every survivor on the next generation with the cache rebuilt once for the
//! whole domain.

use std::{
    cell::Cell,
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use nsh_render_core::{PhysicalSize, RenderStats, RenderUpdate};
use serde_json::json;

use super::support::{
    Rig, SHARED_BYTES, SharedCacheCounter, software_domain, spawn_on, wait_for, wait_for_at_most,
};
use crate::*;

/// Fast recovery so the loss test does not wait out the production backoff.
fn recovery() -> RecoveryOptions {
    RecoveryOptions {
        max_attempts: 3,
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(40),
    }
}

/// Delivers one clock tick and waits until every rig took a turn, so the
/// next tick cannot be folded into an unprocessed one. The caps test is
/// about pacing, not backlog handling.
fn tick_and_wait(domain: &WgpuDeviceDomain, rigs: &[Rig], now: f64) {
    let before: Vec<u64> = rigs.iter().map(Rig::progress).collect();
    domain.tick(now, 1.0 / 120.0);
    wait_for("the paced tick to reach every viewport", || {
        rigs.iter()
            .zip(&before)
            .all(|(rig, before)| rig.progress() > *before)
    });
}

/// The number of delivered frames once the count has stopped changing for
/// a few polls. A frame already in flight lands and is counted before the
/// snapshot, so "a hidden viewport renders nothing" cannot race it.
fn settled_frames(rig: &Rig) -> usize {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = rig.frame_count();
    let mut stable = 0;
    while Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
        let current = rig.frame_count();
        if current == last {
            stable += 1;
            if stable >= 3 {
                return current;
            }
        } else {
            stable = 0;
            last = current;
        }
    }
    last
}

fn spawn_four(recovery: RecoveryOptions) -> (WgpuDeviceDomain, Arc<SharedCacheCounter>, Vec<Rig>) {
    let domain = software_domain(WgpuOptions {
        recovery,
        ..Default::default()
    });
    let shared = Arc::new(SharedCacheCounter::default());
    let rigs: Vec<Rig> = (0..4).map(|_| spawn_on(&domain, shared.clone())).collect();
    for rig in &rigs {
        rig.handle.resize(PhysicalSize::new(64, 64));
        rig.handle.set_continuous(true);
    }
    for rig in &rigs {
        rig.wait_frames(1);
    }
    (domain, shared, rigs)
}

#[test]
fn four_viewports_share_one_domain_and_keep_independent_controls() {
    let (domain, shared, rigs) = spawn_four(RecoveryOptions::default());

    // One shader for the whole domain: four concurrent setups, one cache
    // creation.
    wait_for("the shared shader", || shared.creations() == 1);
    wait_for("the shared entry observed by every viewport", || {
        rigs.iter().all(|rig| {
            rig.state.cache_entries.load(Ordering::SeqCst) == 1
                && rig.state.cache_bytes.load(Ordering::SeqCst) == SHARED_BYTES
        })
    });

    // Independent render scale: each viewport reports its own value.
    rigs[1].handle.set_render_scale(0.5);
    rigs[2].handle.set_render_scale(1.5);
    wait_for("each viewport's render scale", || {
        let scale = |index: usize| rigs[index].stats().map(|stats| stats.render_scale);
        scale(0) == Some(1.0)
            && scale(1) == Some(0.5)
            && scale(2) == Some(1.5)
            && scale(3) == Some(1.0)
    });

    // Independent frame-rate caps under one 120 Hz clock.
    let rates = [Some(120), Some(30), Some(60), None];
    for (rig, rate) in rigs.iter().zip(rates) {
        rig.handle.set_frame_rate(rate);
    }
    domain.tick(10.0, 1.0 / 120.0);
    wait_for("the priming tick", || {
        rigs.iter()
            .all(|rig| rig.stats().is_some_and(|stats| stats.ticks >= 1))
    });
    let base: Vec<RenderStats> = rigs
        .iter()
        .map(|rig| rig.stats().expect("a stats snapshot"))
        .collect();
    // Pace the twelve ticks so a worker finishes each turn before the next
    // arrives: a folded tick would blur the caps, and this test is about
    // the caps, not about handling a backlog (the clock tests cover that).
    for step in 1..=12 {
        tick_and_wait(&domain, &rigs, 10.0 + f64::from(step) / 120.0);
    }
    // The uncapped viewport renders on every one of the twelve ticks, so
    // its snapshot proves the clock delivered all of them.
    wait_for("all twelve ticks delivered", || {
        rigs[3]
            .stats()
            .is_some_and(|stats| stats.ticks >= base[3].ticks + 12)
    });
    // Wait for the renders each cap promises before asserting the bands:
    // the uncapped and 120 fps viewports take nearly every tick, 60 fps
    // takes about half and 30 fps about a quarter.
    wait_for("the capped frames to be collected", || {
        let rendered = |index: usize| {
            rigs[index].stats().map_or(0, |stats| {
                stats.rendered.saturating_sub(base[index].rendered)
            })
        };
        rendered(0) >= 9 && rendered(1) >= 1 && rendered(2) >= 3 && rendered(3) >= 9
    });
    let rendered: Vec<u64> = rigs
        .iter()
        .zip(&base)
        .map(|(rig, base)| {
            rig.stats()
                .expect("a stats snapshot")
                .rendered
                .saturating_sub(base.rendered)
        })
        .collect();
    // A 120 Hz clock under caps of 120, 30, 60 and none: the two fast
    // viewports take nearly every tick, 60 Hz takes half and 30 Hz a
    // quarter. The bands leave room for a completion that lands just after
    // the baseline snapshot; the ordering is the independence proof.
    assert!(
        (1..=5).contains(&rendered[1]),
        "the 30 fps viewport rendered {} of twelve ticks: {rendered:?}",
        rendered[1]
    );
    assert!(
        (3..=9).contains(&rendered[2]),
        "the 60 fps viewport rendered {} of twelve ticks: {rendered:?}",
        rendered[2]
    );
    assert!(
        rendered[0] >= 9,
        "the 120 fps viewport rendered {} of twelve ticks: {rendered:?}",
        rendered[0]
    );
    assert!(
        rendered[3] >= 9,
        "the uncapped viewport rendered {} of twelve ticks: {rendered:?}",
        rendered[3]
    );
    assert!(
        rendered[1] < rendered[2] && rendered[2] <= rendered[0],
        "the caps are independent and ordered 30 < 60 <= 120: {rendered:?}"
    );

    // Independent visibility: a hidden viewport draws nothing while the
    // other three keep rendering.
    rigs[2].handle.set_visible(false);
    rigs[2].handle.update(RenderUpdate::Command {
        name: "hidden".into(),
        args: json!(null),
    });
    wait_for("the hidden state applied", || {
        rigs[2].state.updates.load(Ordering::SeqCst) == 1
    });
    // The hide is applied; let a frame already in flight land before
    // freezing the count. After that no tick reaches the hidden viewport.
    let frozen = settled_frames(&rigs[2]);
    let visible: Vec<(usize, usize)> = [0, 1, 3]
        .into_iter()
        .map(|index| (index, rigs[index].frame_count()))
        .collect();
    domain.tick(20.0, 1.0 / 120.0);
    // A frame on each visible sibling proves the tick was delivered, so the
    // hidden viewport's unchanged count is the behavior under test.
    wait_for("the visible siblings to draw", || {
        visible
            .iter()
            .all(|(index, before)| rigs[*index].frame_count() > *before)
    });
    assert_eq!(
        rigs[2].frame_count(),
        frozen,
        "a hidden viewport renders nothing"
    );
    rigs[2].handle.set_visible(true);
    domain.tick(21.0, 1.0 / 120.0);
    wait_for("the viewport draws again after showing", || {
        rigs[2].frame_count() > frozen
    });

    // Independent reset: only the reset viewport's scene is reset.
    rigs[1].handle.reset();
    wait_for("the reset applied", || {
        rigs[1].state.resets.load(Ordering::SeqCst) == 1
    });
    for (index, rig) in rigs.iter().enumerate() {
        let expected = usize::from(index == 1);
        assert_eq!(
            rig.state.resets.load(Ordering::SeqCst),
            expected,
            "viewport {index} saw somebody else's reset"
        );
    }
    // A reset still draws: the next tick produces a frame.
    let after_reset = rigs[1].frame_count();
    domain.tick(22.0, 1.0 / 120.0);
    wait_for("the reset viewport's frame", || {
        rigs[1].frame_count() > after_reset
    });

    for rig in &rigs {
        assert!(
            rig.errors().is_empty(),
            "an independent-control run reported {:?}",
            rig.errors()
        );
        rig.shutdown();
    }
}

#[test]
fn destroying_one_of_four_viewports_leaves_the_rest_running() {
    let (domain, shared, mut rigs) = spawn_four(RecoveryOptions::default());
    assert_eq!(shared.creations(), 1);

    // Destroy the second viewport: shutdown stops its worker and drops its
    // scene. The other three share the device and keep drawing.
    let dead = rigs.remove(1);
    dead.shutdown();
    let dead_frames = dead.frame_count();

    let before: Vec<usize> = rigs.iter().map(Rig::frame_count).collect();
    let now = Cell::new(30.0);
    wait_for("the three survivors keep drawing", || {
        now.set(now.get() + 1.0 / 120.0);
        domain.tick(now.get(), 1.0 / 120.0);
        rigs.iter()
            .zip(&before)
            .all(|(rig, before)| rig.frame_count() > *before)
    });
    assert!(domain.needs_tick());
    assert_eq!(
        dead.frame_count(),
        dead_frames,
        "the destroyed viewport's worker stopped delivering"
    );
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.errors().is_empty(),
            "destroying a sibling disturbed viewport {index}: {:?}",
            rig.errors()
        );
        assert!(!rig.state.dropped.load(Ordering::SeqCst));
    }
    // The shared device and its one cache entry survive the teardown.
    assert_eq!(shared.creations(), 1);
    for rig in &rigs {
        rig.shutdown();
    }
}

#[test]
fn a_domain_wide_device_loss_recovers_every_surviving_viewport() {
    let (domain, shared, rigs) = spawn_four(recovery());
    wait_for("the first generation everywhere", || {
        rigs.iter().all(|rig| rig.has_frame_at_least(1))
    });
    assert_eq!(shared.creations(), 1);
    let setups: Vec<usize> = rigs
        .iter()
        .map(|rig| rig.state.setups.load(Ordering::SeqCst))
        .collect();
    assert!(setups.iter().all(|&count| count >= 1));

    // Destroy the domain's device: every viewport must restart on the next
    // generation, rebuild its own resources, and share one freshly built
    // cache entry.
    assert!(domain.force_device_lost(), "a live device to destroy");
    let now = Cell::new(100.0);
    wait_for_at_most(
        "every viewport recovered on generation 2",
        Duration::from_secs(15),
        || {
            now.set(now.get() + 1.0 / 120.0);
            domain.tick(now.get(), 1.0 / 120.0);
            rigs.iter().all(|rig| rig.has_frame_at_least(2))
        },
    );

    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            !rig.state.dropped.load(Ordering::SeqCst),
            "the scene of viewport {index} was dropped by recovery"
        );
        assert!(
            rig.state.setups.load(Ordering::SeqCst) >= 2,
            "viewport {index} did not set up on the new device"
        );
        assert!(
            rig.state.teardowns.load(Ordering::SeqCst) >= 1,
            "viewport {index} did not tear its old generation down"
        );
        assert!(
            rig.has_error("ERR_NSH_RENDER_DEVICE_LOST"),
            "viewport {index} did not report the loss: {:?}",
            rig.errors()
        );
        assert!(
            !rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"),
            "viewport {index} gave up: {:?}",
            rig.errors()
        );
        assert_eq!(rig.recovered().len(), 1, "one recovery per viewport");
        let frames = rig.frames();
        assert!(
            frames
                .windows(2)
                .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 <= pair[1].1),
            "viewport {index}: serials climb and generations never go backwards: {frames:?}"
        );
    }
    // One cache entry for the new generation, built once despite four
    // concurrent setups.
    wait_for("one shared shader per generation", || {
        shared.creations() == 2
    });
    wait_for("the new generation's cache entry everywhere", || {
        rigs.iter().all(|rig| {
            rig.state.cache_entries.load(Ordering::SeqCst) == 1
                && rig.state.cache_bytes.load(Ordering::SeqCst) == SHARED_BYTES
        })
    });

    for rig in &rigs {
        rig.shutdown();
    }
}
