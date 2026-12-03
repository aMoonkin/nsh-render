//! Multisampled rendering and picking work together.
//!
//! The same cube-on-a-grid fixture as `pick_parity` renders into a granted
//! 4× target: the colour pass resolves into the presentable IOSurface while
//! the id pass renders into its own single-sample depth, and the picks must
//! answer exactly the draws the 1× backends answer.
//!
//! macOS only: the test needs a real wgpu adapter. An adapter without 4×
//! support reports the downgrade through `targetChanged`; the test then
//! verifies the downgraded path still renders and picks rather than failing
//! on hardware that cannot run it.

#![cfg(target_os = "macos")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_render_core::{EventSink, FrameOutlet, FrameSink, RenderError, RenderEvent};
use nsh_render_runtime::Runtime as _;
use nsh_render_scene::{
    DrawId, Frame as SceneFrame, PickChannels, PickId, PickQuery, PickResult, Scene, View,
};
use nsh_render_wgpu::{NeutralScene, TargetPreference, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

const POSITIONS: [[f32; 2]; 3] = [[160.0, 100.0], [8.0, 8.0], [400.0, 300.0]];

struct PickProbe {
    inner: CubeOnGrid,
    recorded: bool,
    results: Arc<Mutex<Vec<PickResult>>>,
}

impl Scene for PickProbe {
    fn frame(&mut self, view: &View, frame: &mut SceneFrame) -> Result<(), RenderError> {
        self.inner.frame(view, frame)?;
        if !self.recorded {
            self.recorded = true;
            // The centre asks for every channel too: under MSAA the
            // auxiliary passes test against the id pass's one-sample depth.
            frame.pick_query(
                PickQuery::point(POSITIONS[0], PickChannels::ALL).with_camera_generation(5),
            );
            for position in &POSITIONS[1..] {
                frame.pick(*position);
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
fn a_multisampled_target_renders_and_picks_the_same_draw() {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        target: TargetPreference {
            sample_count: 4,
            ..Default::default()
        },
        ..Default::default()
    });
    let runtime = WgpuRuntime::<NeutralScene<PickProbe>>::neutral(domain.clone());
    let results: Arc<Mutex<Vec<PickResult>>> = Arc::new(Mutex::new(Vec::new()));
    let frames = Arc::new(AtomicU64::new(0));
    let errors: Arc<Mutex<Vec<RenderError>>> = Arc::new(Mutex::new(Vec::new()));
    let frames_sink: FrameSink = {
        let frames = frames.clone();
        Arc::new(move |_| {
            frames.fetch_add(1, Ordering::Relaxed);
        })
    };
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
        NeutralScene::new(PickProbe {
            inner: CubeOnGrid::new(),
            recorded: false,
            results: results.clone(),
        }),
        FrameOutlet::new(frames_sink),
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
    assert!(errors.is_empty(), "the MSAA worker reported {errors:?}");
    let granted = domain.capabilities().sample_count;
    eprintln!("MSAA grant: {granted} samples");
    assert!(
        frames.load(Ordering::Relaxed) > 0,
        "the MSAA target rendered no frame"
    );
    let results = results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(results.len(), POSITIONS.len(), "{results:?}");
    let mut answers: Vec<(PickId, Option<DrawId>)> = results
        .iter()
        .map(|result| (result.id, result.draw))
        .collect();
    answers.sort_by_key(|(id, _)| id.0);
    assert_eq!(
        answers,
        [
            (PickId(0), Some(DrawId(0))),
            (PickId(1), None),
            (PickId(2), None)
        ],
        "the multisampled id pass disagreed (granted {granted} samples)"
    );
    let centre = results
        .iter()
        .find(|result| result.id == PickId(0))
        .expect("the centre's answer");
    assert_eq!(centre.camera_generation, Some(5));
    let depth = centre.depth.expect("the centre requested a depth");
    assert!(
        (0.0..=1.0).contains(&depth),
        "MSAA depth {depth} is outside 0..=1"
    );
    let normal = centre.normal.expect("the centre requested a normal");
    let length = (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
    assert!(
        (length - 1.0).abs() <= 0.05,
        "MSAA normal is not unit: {normal:?}"
    );
    assert!(centre.uv.is_some(), "the centre requested a UV under MSAA");
}

fn answer_count(results: &Arc<Mutex<Vec<PickResult>>>) -> usize {
    results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .len()
}
