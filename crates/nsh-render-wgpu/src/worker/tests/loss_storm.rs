//! Device-loss storm tests.
//!
//! Repeated losses across several viewports exercise the recovery budget,
//! the cache invalidation each new generation performs, and the rule that a
//! generation living past `stable_for` resets the restart budget instead of
//! counting toward exhaustion.

use std::{
    cell::Cell,
    sync::{Arc, atomic::Ordering},
    thread,
    time::{Duration, Instant},
};

use nsh_render_core::PhysicalSize;

use super::support::{
    Rig, SHARED_BYTES, SharedCacheCounter, software_domain, spawn_on, wait_for, wait_for_at_most,
};
use crate::*;

/// A backoff whose `stable_for` (eight times `max_backoff`) is comfortably
/// larger than a software device's creation latency. The retry waits stay
/// tiny because the attempt budgets are small, so the budget tests are not
/// slowed; only the "this generation proved stable" threshold moves well
/// past any device-creation or first-frame latency a busy host pays.
fn storm_recovery(max_attempts: u32) -> RecoveryOptions {
    RecoveryOptions {
        max_attempts,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(250),
    }
}

fn spawn_views(
    domain: &WgpuDeviceDomain,
    shared: &Arc<SharedCacheCounter>,
    count: usize,
) -> Vec<Rig> {
    let rigs: Vec<Rig> = (0..count)
        .map(|_| spawn_on(domain, shared.clone()))
        .collect();
    for rig in &rigs {
        rig.handle.resize(PhysicalSize::new(64, 64));
        rig.handle.set_continuous(true);
    }
    for rig in &rigs {
        rig.wait_generation(1);
    }
    rigs
}

/// Destroys the current device and drives the clock until every viewport
/// rendered a frame of `generation`.
fn force_loss_and_recover(
    domain: &WgpuDeviceDomain,
    rigs: &[Rig],
    generation: u64,
    now: &Cell<f64>,
) {
    assert!(domain.force_device_lost(), "a live device to destroy");
    wait_for_at_most(
        &format!("every viewport on generation {generation}"),
        Duration::from_secs(20),
        || {
            now.set(now.get() + 1.0 / 120.0);
            domain.tick(now.get(), 1.0 / 120.0);
            rigs.iter().all(|rig| rig.has_frame_at_least(generation))
        },
    );
}

#[test]
fn every_generation_rebuilds_the_shared_cache_once_under_contention() {
    let domain = software_domain(WgpuOptions {
        recovery: storm_recovery(8),
        ..Default::default()
    });
    let shared = Arc::new(SharedCacheCounter::default());
    let rigs = spawn_views(&domain, &shared, 3);
    wait_for("the first generation's shared shader", || {
        shared.creations() == 1
    });

    let now = Cell::new(100.0);
    for generation in 2..=4_u64 {
        force_loss_and_recover(&domain, &rigs, generation, &now);
        // The new device generation invalidated the old entry; three
        // concurrent setups rebuild it exactly once.
        wait_for(
            &format!("one shared creation for generation {generation}"),
            || shared.creations() == generation as usize,
        );
        wait_for("the cache holds only this generation's entry", || {
            rigs.iter().all(|rig| {
                rig.state.cache_entries.load(Ordering::SeqCst) == 1
                    && rig.state.cache_bytes.load(Ordering::SeqCst) == SHARED_BYTES
            })
        });
        for (index, rig) in rigs.iter().enumerate() {
            assert!(
                rig.has_error("ERR_NSH_RENDER_DEVICE_LOST"),
                "viewport {index} did not report the loss: {:?}",
                rig.errors()
            );
            assert!(
                !rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"),
                "viewport {index} gave up while the budget was ample: {:?}",
                rig.errors()
            );
            assert_eq!(
                rig.recovered().len(),
                generation as usize - 1,
                "viewport {index} reported a different number of recoveries"
            );
        }
    }
    assert_eq!(domain.current_generation(), 4);
    assert_eq!(shared.creations(), 4);
    for rig in &rigs {
        rig.shutdown();
    }
}

#[test]
fn rapid_unstable_losses_exhaust_the_recovery_budget() {
    let domain = software_domain(WgpuOptions {
        recovery: storm_recovery(2),
        ..Default::default()
    });
    let shared = Arc::new(SharedCacheCounter::default());
    let rigs = spawn_views(&domain, &shared, 2);

    let now = Cell::new(200.0);
    // The highest generation already destroyed. The loop only loses a
    // generation after every still-running viewport has rendered it, so a
    // loss can never be swallowed by a domain still creating a device.
    let mut destroyed = 0_u64;
    let mut losses = 0_u32;
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if rigs
            .iter()
            .all(|rig| rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"))
        {
            break;
        }
        let generation = domain.current_generation();
        let running: Vec<&Rig> = rigs
            .iter()
            .filter(|rig| !rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"))
            .collect();
        if generation > destroyed
            && running.iter().all(|rig| rig.has_frame_at_least(generation))
            && domain.force_device_lost()
        {
            destroyed = generation;
            losses += 1;
        }
        now.set(now.get() + 1.0 / 120.0);
        domain.tick(now.get(), 1.0 / 120.0);
        thread::sleep(Duration::from_millis(1));
    }

    assert!(
        losses >= 3,
        "the storm destroyed only {losses} generations before giving up"
    );
    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"),
            "viewport {index} never exhausted its budget; errors: {:?}",
            rig.errors()
        );
        wait_for(&format!("viewport {index}'s worker to stop"), || {
            rig.state.dropped.load(Ordering::SeqCst)
        });
    }
}

#[test]
fn a_generation_that_outlives_stable_for_resets_the_budget() {
    let recovery = storm_recovery(2);
    // Two rapid losses leave the restart streak at the budget's edge; a
    // third rapid loss would exhaust it.
    let stable_for = recovery.max_backoff * 8;
    let domain = software_domain(WgpuOptions {
        recovery,
        ..Default::default()
    });
    let shared = Arc::new(SharedCacheCounter::default());
    let rigs = spawn_views(&domain, &shared, 2);

    let now = Cell::new(300.0);
    force_loss_and_recover(&domain, &rigs, 2, &now);
    force_loss_and_recover(&domain, &rigs, 3, &now);

    // Let generation 3 live past `stable_for` while the viewports keep
    // rendering: the next restart is a fresh episode, not a continuation.
    let quiet_until = Instant::now() + stable_for + Duration::from_millis(100);
    while Instant::now() < quiet_until {
        now.set(now.get() + 1.0 / 120.0);
        domain.tick(now.get(), 1.0 / 120.0);
        thread::sleep(Duration::from_millis(2));
    }
    force_loss_and_recover(&domain, &rigs, 4, &now);

    for (index, rig) in rigs.iter().enumerate() {
        assert!(
            !rig.has_error("ERR_NSH_RENDER_RECOVERY_EXHAUSTED"),
            "viewport {index} exhausted a budget a stable generation reset: {:?}",
            rig.errors()
        );
        assert!(
            rig.has_frame_at_least(4),
            "viewport {index} did not recover after the stable generation"
        );
        assert_eq!(
            rig.recovered().len(),
            3,
            "viewport {index} lost track of its recovery episodes"
        );
    }
    assert_eq!(domain.current_generation(), 4);
    // One rebuild per generation, including the ones the storm replaced.
    assert_eq!(shared.creations(), 4);
    for rig in &rigs {
        rig.shutdown();
    }
}
