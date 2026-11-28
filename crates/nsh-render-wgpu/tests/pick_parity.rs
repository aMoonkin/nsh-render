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
use nsh_render_scene::{DrawId, Frame as SceneFrame, PickId, PickResult, Scene, View};
use nsh_render_wgpu::{NeutralScene, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The picks every backend answers: the cube's centre, a background
/// corner, and a position outside the view. The frame assigns their ids
/// (0, 1, 2 on the first frame), and both workers seed from 0.
const POSITIONS: [[f32; 2]; 3] = [[160.0, 100.0], [8.0, 8.0], [400.0, 300.0]];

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
            for position in POSITIONS {
                frame.pick(position);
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
        [
            (PickId(0), Some(DrawId(0))),
            (PickId(1), None),
            (PickId(2), None)
        ],
        "the centre is the cube; the corner and the outside are not"
    );
}

/// Pick id and answer per pick, sorted by id.
fn answers(results: &[PickResult]) -> Vec<(PickId, Option<DrawId>)> {
    let mut answers: Vec<(PickId, Option<DrawId>)> = results
        .iter()
        .map(|result| (result.id, result.draw))
        .collect();
    answers.sort_by_key(|(id, _)| id.0);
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
    while Instant::now() < deadline && answer_count(&results) < POSITIONS.len() {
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
    assert_eq!(results.len(), POSITIONS.len(), "{results:?}");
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
    while Instant::now() < deadline && answer_count(&results) < POSITIONS.len() {
        now += 1.0 / 60.0;
        runtime.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    let results = results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(results.len(), POSITIONS.len(), "{results:?}");
    results
}

fn answer_count(results: &Arc<Mutex<Vec<PickResult>>>) -> usize {
    results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .len()
}
