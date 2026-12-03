//! The backpressure worker tests.

use super::support::wait_for;

use std::{
    sync::{Arc, Condvar, Mutex, atomic::AtomicUsize},
    time::Duration,
};

use crate::*;

/// A scene that renders nothing and records the updates it applied and
/// how often `reset` ran. Its `setup` waits on a gate so the test
/// decides when the worker's first generation may exist, and can fail
/// its first calls to keep the worker generation-less during a recovery
/// backoff.
struct TestScene {
    updates: Arc<Mutex<Vec<u64>>>,
    resets: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    fail_setups: usize,
    setup_calls: usize,
}

impl WgpuScene for TestScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        let (open, released) = &*self.gate;
        let mut open = open.lock().unwrap_or_else(|e| e.into_inner());
        while !*open {
            open = released.wait(open).unwrap_or_else(|e| e.into_inner());
        }
        drop(open);
        self.setup_calls += 1;
        if self.setup_calls <= self.fail_setups {
            return Err(RenderError::invalid("forced setup failure"));
        }
        Ok(())
    }

    fn update(&mut self, _cx: &WgpuContext, update: RenderUpdate) -> Result<(), RenderError> {
        if let RenderUpdate::Command { args, .. } = update {
            self.updates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(args.as_u64().expect("a sequence number"));
        }
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        _target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        Ok(())
    }

    fn reset(&mut self, _cx: &WgpuContext) {
        self.resets.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for TestScene {
    fn drop(&mut self) {
        self.dropped.store(true, Ordering::SeqCst);
    }
}

struct Rig {
    updates: Arc<Mutex<Vec<u64>>>,
    resets: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    frames: Arc<AtomicU64>,
    gate: Arc<(Mutex<bool>, Condvar)>,
    handle: WgpuHandle,
}

impl Rig {
    fn updates(&self) -> Vec<u64> {
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn frames(&self) -> u64 {
        self.frames.load(Ordering::SeqCst)
    }

    /// Lets the scene's `setup` proceed.
    fn open_setup_gate(&self) {
        let (open, released) = &*self.gate;
        *open.lock().unwrap_or_else(|e| e.into_inner()) = true;
        released.notify_all();
    }

    fn update(&self, sequence: u64) {
        self.handle.update(RenderUpdate::Command {
            name: "seq".into(),
            args: sequence.into(),
        });
    }

    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
    }
}

/// Spawns a worker whose scene blocks in `setup` until
/// `Rig::open_setup_gate`: messages sent before that are processed in
/// order once the worker moves on. `fail_setups` setup calls fail after
/// the gate opens, driving a real recovery backoff.
fn spawn_rig(fail_setups: usize) -> Rig {
    spawn_rig_with_capacity(fail_setups, 4096)
}

/// [`spawn_rig`] with an explicit bounded update channel, so a test can fill
/// it and prove a caller never blocks on the worker.
fn spawn_rig_with_capacity(fail_setups: usize, update_capacity: usize) -> Rig {
    let updates = Arc::new(Mutex::new(Vec::new()));
    let resets = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let frames = Arc::new(AtomicU64::new(0));
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        update_capacity,
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..Default::default()
    });
    let frame_sink: FrameSink = {
        let frames = frames.clone();
        Arc::new(move |_| {
            frames.fetch_add(1, Ordering::SeqCst);
        })
    };
    let event_sink: EventSink = Arc::new(|_| {});
    let scene = TestScene {
        updates: updates.clone(),
        resets: resets.clone(),
        dropped: dropped.clone(),
        gate: gate.clone(),
        fail_setups,
        setup_calls: 0,
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    handle.set_continuous(true);
    Rig {
        updates,
        resets,
        dropped,
        frames,
        gate,
        handle,
    }
}

#[test]
fn a_concurrent_overload_episode_reports_exactly_one_recovery() {
    // Drops and deliveries from several threads contend on one latch. Only
    // one of them may observe the episode's recovery, and the total it
    // reports must be exactly the drops recorded — never double-counted.
    let latch = Arc::new(OverloadLatch::default());
    let drops = 64_u64;
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let latch = latch.clone();
            std::thread::spawn(move || {
                for _ in 0..drops / 4 {
                    latch.note_drop();
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().expect("the drop thread");
    }
    let recovered = Arc::new(Mutex::new(Vec::new()));
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let latch = latch.clone();
            let recovered = recovered.clone();
            std::thread::spawn(move || {
                for _ in 0..RECOVERY_DELIVERIES {
                    if let Some(dropped) = latch.note_delivery() {
                        recovered
                            .lock()
                            .unwrap_or_else(|poison| poison.into_inner())
                            .push(dropped);
                    }
                }
            })
        })
        .collect();
    for worker in workers {
        worker.join().expect("the delivery thread");
    }
    let recovered = recovered
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(
        recovered,
        [drops],
        "exactly one recovery reports the episode's total"
    );
}

#[test]
fn overload_reports_one_error_per_episode() {
    let latch = OverloadLatch::default();
    assert_eq!(latch.note_drop(), 1, "the first drop is reported");
    assert_eq!(latch.note_drop(), 2, "later drops only count");
    // A single delivery is not a recovery: a channel that flaps at its
    // bound would otherwise report an episode per gap.
    for delivered in 1..RECOVERY_DELIVERIES {
        assert_eq!(latch.note_delivery(), None, "delivery {delivered}");
    }
    assert_eq!(latch.note_delivery(), Some(2), "the sustained recovery");
    assert_eq!(latch.note_delivery(), None, "the episode ended");
    // A drop after the recovery is a new episode: reported again.
    assert_eq!(latch.note_drop(), 1);
    // A reset forgets the episode without reporting it.
    latch.clear();
    assert_eq!(latch.note_delivery(), None);
    assert_eq!(latch.note_drop(), 1, "a forgotten episode restarts");
}

#[test]
fn reset_drops_pending_updates_and_calls_the_scene() {
    let rig = spawn_rig(0);
    // Sent while the worker is still in its first `setup`: update 1 is
    // queued when the reset runs, so the reset drops it and the scene
    // never applies it.
    rig.update(1);
    rig.handle.reset();
    rig.update(2);
    rig.open_setup_gate();
    wait_for("the updates surviving the reset", || rig.updates() == [2]);
    // The reset is ordered before update 2: it already ran.
    assert_eq!(rig.resets.load(Ordering::SeqCst), 1);
    // Updates sent after the reset still reach the scene...
    rig.update(3);
    wait_for("the post-reset update", || rig.updates() == [2, 3]);
    // ... and the worker keeps rendering frames.
    let frames = rig.frames();
    wait_for("frames after the reset", || rig.frames() >= frames + 2);
    rig.shutdown();
}

#[test]
fn reset_before_a_generation_still_clears_the_queue() {
    // The first two setup calls fail: the worker spends a recovery
    // backoff with no generation at all, and the reset is processed
    // there — the queue clears, the scene's reset cannot run, and
    // nothing panics.
    let rig = spawn_rig(2);
    rig.update(1);
    rig.handle.reset();
    rig.update(2);
    rig.open_setup_gate();
    wait_for("the updates surviving the reset", || rig.updates() == [2]);
    assert_eq!(rig.resets.load(Ordering::SeqCst), 0);
    // Recovery then establishes a generation and rendering continues.
    wait_for("frames after the recovery", || rig.frames() > 0);
    rig.shutdown();
}

#[test]
fn a_control_plane_reset_during_recovery_keeps_post_reset_updates() {
    // Two rapid setup failures put the worker in its recovery backoff, the
    // full channel sends the reset to the control plane, and the worker
    // drains the channel while it waits. A reset applied *after* that drain
    // (or before a newer update is queued) would silently wipe the update
    // the application sent after it.
    let rig = spawn_rig_with_capacity(2, 8);
    let update = |sequence: u64| RenderUpdate::Command {
        name: "seq".into(),
        args: sequence.into(),
    };
    // Fill the bounded channel: the spawn's control writes already queued
    // wakes, so keep sending until an update no longer fits.
    let mut post = 1_u64;
    while rig.handle.try_update(update(post)) {
        post += 1;
        assert!(post < 64, "the update channel never filled");
    }
    // The channel is full: the reset travels on the control plane.
    rig.handle.reset();
    rig.open_setup_gate();
    // The first send that fits proves the worker drained the channel during
    // its backoff — the reset is now pending on the control plane.
    wait_for("the channel to free during recovery", || {
        rig.handle.try_update(update(post))
    });
    wait_for("the post-reset update applied", || {
        rig.updates().contains(&post)
    });
    assert_eq!(
        rig.updates(),
        [post],
        "the reset dropped the pre-reset updates, not the post-reset one"
    );
    assert_eq!(
        rig.resets.load(Ordering::SeqCst),
        0,
        "the reset ran while no generation existed: the queue cleared, the scene had nothing to reset"
    );
    rig.shutdown();
}

#[test]
fn reset_never_blocks_when_the_update_channel_is_full() {
    // One message fills the channel; the worker is still in `setup`, so it
    // cannot drain it. A blocking reset would wait here forever.
    let rig = spawn_rig_with_capacity(0, 1);
    rig.update(1);
    let handle = rig.handle.clone();
    let (returned, was_returned) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        handle.reset();
        let _ = returned.send(());
    });
    was_returned
        .recv_timeout(Duration::from_secs(1))
        .expect("reset must return without waiting for channel room");
    // The reset reaches the worker on the control plane, before it drains
    // the channel: the queued update predates it and is dropped.
    rig.open_setup_gate();
    wait_for("the control-plane reset", || {
        rig.resets.load(Ordering::SeqCst) == 1
    });
    rig.update(2);
    wait_for("the post-reset update", || rig.updates() == [2]);
    rig.shutdown();
}
