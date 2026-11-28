//! The recovery worker tests.

use super::support::wait_for;

use serde_json::{Value as JsonValue, json};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use crate::*;

/// A scene that renders nothing (the untouched target still presents) and
/// records what the worker did: setups, teardowns, applied updates and
/// whether the scene object was dropped. Test knobs force a real device
/// loss (`destroy_at_serial`) and failing `setup` calls
/// (`fail_setup_from`/`fail_setup_count`) without any global state.
struct TestScene {
    updates: Arc<Mutex<Vec<u64>>>,
    setup_calls: Arc<AtomicUsize>,
    teardowns: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    destroy_at_serial: Option<u64>,
    fail_setup_from: usize,
    fail_setup_count: usize,
}

impl WgpuScene for TestScene {
    fn setup(&mut self, cx: &WgpuContext) -> Result<(), RenderError> {
        let call = self.setup_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if self.fail_setup_from > 0
            && call >= self.fail_setup_from
            && call < self.fail_setup_from.saturating_add(self.fail_setup_count)
        {
            return Err(RenderError::invalid(format!("forced setup failure {call}")));
        }
        cx.emit("deviceReady", json!({ "generation": cx.generation }));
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

    fn render(&mut self, cx: &WgpuContext, target: &mut WgpuTarget<'_>) -> Result<(), RenderError> {
        if self.destroy_at_serial == Some(target.serial) {
            cx.device.destroy();
        }
        Ok(())
    }

    fn teardown(&mut self) {
        self.teardowns.fetch_add(1, Ordering::SeqCst);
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
    errors: Mutex<Vec<RenderError>>,
    business: Mutex<Vec<(String, JsonValue)>>,
}

struct Rig {
    observed: Arc<Observed>,
    updates: Arc<Mutex<Vec<u64>>>,
    setup_calls: Arc<AtomicUsize>,
    teardowns: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    handle: WgpuHandle,
}

fn fast_recovery() -> RecoveryOptions {
    RecoveryOptions {
        max_attempts: 3,
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(40),
    }
}

fn spawn_rig(
    recovery: RecoveryOptions,
    destroy_at_serial: Option<u64>,
    fail_setup_from: usize,
    fail_setup_count: usize,
) -> Rig {
    let observed = Arc::new(Observed::default());
    let updates = Arc::new(Mutex::new(Vec::new()));
    let setup_calls = Arc::new(AtomicUsize::new(0));
    let teardowns = Arc::new(AtomicUsize::new(0));
    let dropped = Arc::new(AtomicBool::new(false));
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        recovery,
        ..Default::default()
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
            _ => {}
        })
    };
    let scene = TestScene {
        updates: updates.clone(),
        setup_calls: setup_calls.clone(),
        teardowns: teardowns.clone(),
        dropped: dropped.clone(),
        destroy_at_serial,
        fail_setup_from,
        fail_setup_count,
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    handle.set_continuous(true);
    Rig {
        observed,
        updates,
        setup_calls,
        teardowns,
        dropped,
        handle,
    }
}

fn errors(rig: &Rig) -> Vec<RenderError> {
    rig.observed
        .errors
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn business(rig: &Rig) -> Vec<(String, JsonValue)> {
    rig.observed
        .business
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn frames(rig: &Rig) -> Vec<(u64, u64)> {
    rig.observed
        .frames
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

fn recovered(rig: &Rig) -> Vec<JsonValue> {
    business(rig)
        .into_iter()
        .filter(|(name, _)| name == "deviceRecovered")
        .map(|(_, data)| data)
        .collect()
}

#[test]
fn recovers_after_device_loss_and_keeps_update_order() {
    let rig = spawn_rig(fast_recovery(), Some(2), 0, 0);
    for sequence in 1..=3_u64 {
        rig.handle.update(RenderUpdate::Command {
            name: "seq".into(),
            args: sequence.into(),
        });
    }
    wait_for("deviceRecovered", || !recovered(&rig).is_empty());
    // Updates sent across the restart keep their order.
    for sequence in 4..=6_u64 {
        rig.handle.update(RenderUpdate::Command {
            name: "seq".into(),
            args: sequence.into(),
        });
    }
    wait_for("the updates applied in order", || {
        *rig.updates.lock().unwrap_or_else(|e| e.into_inner()) == [1, 2, 3, 4, 5, 6]
    });
    // Frames flow again on a new generation, with serials still climbing.
    wait_for("frames of the new generation", || {
        frames(&rig).iter().any(|&(_, generation)| generation >= 2)
    });
    let frames = frames(&rig);
    assert!(frames.iter().any(|&(_, generation)| generation == 1));
    assert!(
        frames
            .windows(2)
            .all(|pair| pair[0].0 < pair[1].0 && pair[0].1 <= pair[1].1),
        "serials increase and generations never go backwards: {frames:?}"
    );
    let errors = errors(&rig);
    assert!(
        errors
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_DEVICE_LOST"),
        "the loss is reported as an error: {errors:?}"
    );
    assert!(
        !errors
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_RECOVERY_EXHAUSTED")
    );
    // The scene survived: torn down and set up again, never dropped.
    assert!(rig.setup_calls.load(Ordering::SeqCst) >= 2);
    assert!(rig.teardowns.load(Ordering::SeqCst) >= 1);
    assert!(!rig.dropped.load(Ordering::SeqCst));
    let recovered = recovered(&rig);
    assert_eq!(recovered.len(), 1, "one recovery episode: {recovered:?}");
    assert_eq!(recovered[0]["cause"], "ERR_NSH_RENDER_DEVICE_LOST");
    rig.handle.shutdown();
    wait_for("worker shutdown", || rig.dropped.load(Ordering::SeqCst));
}

#[test]
fn recovers_after_a_failing_setup() {
    // The second setup call (the first recovery retry) fails once.
    let rig = spawn_rig(fast_recovery(), Some(1), 2, 1);
    wait_for("deviceRecovered", || !recovered(&rig).is_empty());
    let recovered = recovered(&rig);
    assert_eq!(recovered.len(), 1);
    // The first recovery attempt met the failing setup; the retry worked.
    assert_eq!(recovered[0]["attempts"], 2);
    wait_for("frames of the new generation", || {
        frames(&rig).iter().any(|&(_, generation)| generation >= 2)
    });
    // Only the causing failure is an event; the retried setup failure is
    // logged, so one recovery is one error, not a storm.
    let errors = errors(&rig);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].code, "ERR_NSH_RENDER_DEVICE_LOST");
    rig.handle.shutdown();
    wait_for("worker shutdown", || rig.dropped.load(Ordering::SeqCst));
}

#[test]
fn gives_up_after_bounded_attempts() {
    let started = Instant::now();
    let rig = spawn_rig(fast_recovery(), Some(1), 2, usize::MAX);
    wait_for("the terminal error", || {
        errors(&rig)
            .iter()
            .any(|error| error.code == "ERR_NSH_RENDER_RECOVERY_EXHAUSTED")
    });
    // Backoff paced the retries: 20 ms before attempt 2, 40 ms before 3.
    assert!(
        started.elapsed() >= Duration::from_millis(60),
        "the backoff spaced the attempts"
    );
    // Exactly the cause and the terminal give-up reach the app; every
    // failed attempt in between is only logged.
    let errors = errors(&rig);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert_eq!(errors[0].code, "ERR_NSH_RENDER_DEVICE_LOST");
    assert!(recovered(&rig).is_empty());
    // The terminal error stops the worker and drops the scene.
    wait_for("the worker to stop", || rig.dropped.load(Ordering::SeqCst));
    assert!(rig.setup_calls.load(Ordering::SeqCst) >= 3);
}
