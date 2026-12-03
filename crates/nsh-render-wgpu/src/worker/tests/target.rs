//! The target worker tests.

use super::support::wait_for;

use serde_json::{Value as JsonValue, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::*;

/// A scene that renders nothing; the worker's `targetChanged` report is
/// observed through the business events, frames through the frame sink.
struct TestScene {
    dropped: Arc<AtomicBool>,
}

impl WgpuScene for TestScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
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
    business: Mutex<Vec<(String, JsonValue)>>,
    frames: AtomicU64,
}

struct Rig {
    observed: Arc<Observed>,
    dropped: Arc<AtomicBool>,
    handle: WgpuHandle,
}

impl Rig {
    fn target_changed(&self) -> Vec<JsonValue> {
        self.observed
            .business
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(name, _)| name == "targetChanged")
            .map(|(_, data)| data.clone())
            .collect()
    }

    fn frames(&self) -> u64 {
        self.observed.frames.load(Ordering::SeqCst)
    }

    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || self.dropped.load(Ordering::SeqCst));
    }
}

fn spawn_rig(preference: TargetPreference) -> Rig {
    let observed = Arc::new(Observed::default());
    let dropped = Arc::new(AtomicBool::new(false));
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        target: preference,
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..Default::default()
    });
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |_| {
            observed.frames.fetch_add(1, Ordering::SeqCst);
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| {
            if let RenderEvent::Business { name, data } = event {
                observed
                    .business
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push((name.to_string(), data));
            }
        })
    };
    let scene = TestScene {
        dropped: dropped.clone(),
    };
    let handle = domain.spawn(scene, FrameOutlet::new(frame_sink), event_sink);
    handle.resize(PhysicalSize::new(64, 64));
    handle.set_continuous(true);
    Rig {
        observed,
        dropped,
        handle,
    }
}

#[test]
fn target_downgrades_are_reported_once_as_target_changed() {
    // A count wgpu never supports (not a power of two) is a deterministic
    // downgrade on every adapter; a supported 4x is covered by the MSAA
    // grant test.
    let rig = spawn_rig(TargetPreference {
        sample_count: 3,
        ..Default::default()
    });
    wait_for("the targetChanged report", || {
        !rig.target_changed().is_empty()
    });
    let events = rig.target_changed();
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!(event["requested"]["sampleCount"], 3);
    assert_eq!(event["requested"]["colorSpace"], "srgb");
    assert_eq!(event["requested"]["alpha"], "opaque");
    assert_eq!(event["granted"]["sampleCount"], 1);
    assert_eq!(event["granted"]["colorSpace"], "srgb");
    assert_eq!(event["granted"]["alpha"], "opaque");
    assert_eq!(event["granted"]["copySource"], true);
    #[cfg(target_vendor = "apple")]
    let expected_format = "bgra8";
    #[cfg(not(target_vendor = "apple"))]
    let expected_format = "rgba8";
    assert_eq!(event["granted"]["format"], JsonValue::from(expected_format));
    assert_eq!(event["reasons"], json!(["msaa-sample-count-not-supported"]));
    // Frames keep flowing; the report is not repeated.
    let frames = rig.frames();
    wait_for("more frames", || rig.frames() >= frames + 3);
    assert_eq!(
        rig.target_changed().len(),
        1,
        "still exactly one report: {:?}",
        rig.target_changed()
    );
    rig.shutdown();
}

#[test]
fn a_fully_granted_preference_reports_no_target_changed() {
    let rig = spawn_rig(TargetPreference::default());
    // Render a few frames: no downgrade exists, so nothing is reported.
    wait_for("the first frames", || rig.frames() >= 3);
    assert!(
        rig.target_changed().is_empty(),
        "{:?}",
        rig.target_changed()
    );
    rig.shutdown();
}
