//! Runtime picking answers the same scene identically on wgpu and on the
//! software backend.
//!
//! Both runtimes drive the same `nsh_render_scene` draw list (the
//! cube-on-a-grid fixture the golden and neutral-parity tests share) and
//! the same three picks: the cube's centre, a background corner and a
//! position outside the view. The answer is the draw id the frame handed
//! the cube (`DrawId(0)`), or `None`.
//!
//! macOS only: the test needs a real wgpu adapter, and macOS is the
//! platform the full matrix runs here. The software half runs everywhere.

#![cfg(target_os = "macos")]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nsh_render_core::{EventSink, FrameOutlet, FrameSink, RenderError, RenderEvent};
use nsh_render_cpu::CpuRuntime;
use nsh_render_runtime::{RenderOptions, Runtime as _, ViewHandle};
use nsh_render_scene::{DrawId, Frame as SceneFrame, PickResult, Scene, View};
use nsh_render_wgpu::{NeutralScene, SceneEvents, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The picks every backend answers: the cube's centre, a background
/// corner, and a position outside the view.
const REQUESTS: [(u64, [f32; 2]); 3] = [(1, [160.0, 100.0]), (2, [8.0, 8.0]), (3, [400.0, 300.0])];

/// The fixture scene plus the same three picks on its first frame.
struct PickProbe {
    inner: CubeOnGrid,
    recorded: bool,
    results: Arc<Mutex<Vec<PickResult>>>,
}

impl PickProbe {
    fn new(results: Arc<Mutex<Vec<PickResult>>>) -> Self {
        Self {
            inner: CubeOnGrid::new(),
            recorded: false,
            results,
        }
    }
}

impl Scene for PickProbe {
    fn frame(&mut self, view: &View, frame: &mut SceneFrame) -> Result<(), RenderError> {
        self.inner.frame(view, frame)?;
        if !self.recorded {
            self.recorded = true;
            for (request_id, position) in REQUESTS {
                frame.pick(request_id, position);
            }
        }
        Ok(())
    }

    fn picked(&mut self, result: PickResult) {
        self.results
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .push(result);
    }
}

impl SceneEvents for PickProbe {}

#[test]
fn picking_answers_the_same_draw_on_both_backends() {
    let software = pick_on_cpu();
    let wgpu = pick_on_wgpu();
    assert_eq!(
        answers(&wgpu),
        answers(&software),
        "the backends disagree about the picked draws"
    );
    assert_eq!(
        answers(&wgpu),
        [(1, Some(DrawId(0))), (2, None), (3, None)],
        "the centre is the cube; the corner and the outside are not"
    );
}

/// Request id and answer per pick, sorted by request id.
fn answers(results: &[PickResult]) -> Vec<(u64, Option<DrawId>)> {
    let mut answers: Vec<(u64, Option<DrawId>)> = results
        .iter()
        .map(|result| (result.request_id, result.draw))
        .collect();
    answers.sort_by_key(|(request_id, _)| *request_id);
    answers
}

fn pick_on_wgpu() -> Vec<PickResult> {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..Default::default()
    });
    let runtime = WgpuRuntime::<NeutralScene<PickProbe>>::neutral(domain.clone());
    let results = Arc::new(Mutex::new(Vec::new()));
    let errors = Arc::new(Mutex::new(Vec::new()));
    let frames: FrameSink = Arc::new(|_| {});
    let events: EventSink = {
        let errors = errors.clone();
        Arc::new(move |event| {
            if let RenderEvent::Error(error) = event {
                errors
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(error);
            }
        })
    };
    let handle = runtime.spawn(
        NeutralScene::new(PickProbe::new(results.clone())),
        FrameOutlet::new(frames),
        events,
    );
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    handle.set_continuous(true);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut now = 0.0_f64;
    while Instant::now() < deadline && answer_count(&results) < REQUESTS.len() {
        now += 1.0 / 60.0;
        domain.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    let errors = errors.lock().unwrap_or_else(|poison| poison.into_inner());
    assert!(errors.is_empty(), "the wgpu worker reported {errors:?}");
    let results = results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(results.len(), REQUESTS.len(), "{results:?}");
    results
}

fn pick_on_cpu() -> Vec<PickResult> {
    let runtime = CpuRuntime::new(RenderOptions::default());
    let results = Arc::new(Mutex::new(Vec::new()));
    let frames: FrameSink = Arc::new(|_| {});
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(
        PickProbe::new(results.clone()),
        FrameOutlet::new(frames),
        events,
    );
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut now = 0.0_f64;
    while Instant::now() < deadline && answer_count(&results) < REQUESTS.len() {
        now += 1.0 / 60.0;
        runtime.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    let results = results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(results.len(), REQUESTS.len(), "{results:?}");
    results
}

fn answer_count(results: &Arc<Mutex<Vec<PickResult>>>) -> usize {
    results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .len()
}
