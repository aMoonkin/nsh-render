//! Runtime picking answers the same scene identically on wgpu and on the
//! software backend.
//!
//! Both runtimes drive the same `nsh_render_scene` draw list (the
//! cube-on-a-grid fixture the golden and neutral-parity tests share) and the
//! same requests: a point pick asking for every channel, a coalesced hover,
//! a box over the cube, a box over the background and a point outside the
//! view. Ids, box selections, depth, normal, UV and the camera-generation
//! tag must all agree.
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
use nsh_render_scene::{
    DrawId, Frame as SceneFrame, PickChannels, PickId, PickKind, PickQuery, PickResult, Scene, View,
};
use nsh_render_wgpu::{NeutralScene, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The cube's centre on screen.
const CENTRE: [f32; 2] = [160.0, 100.0];
/// A background corner.
const CORNER: [f32; 2] = [8.0, 8.0];
/// Outside the view.
const OUTSIDE: [f32; 2] = [-10.0, 300.0];
/// A camera tag the scene attaches to two of its queries.
const CAMERA_GENERATION: u64 = 42;
const OUTSIDE_CAMERA_GENERATION: u64 = 7;

/// The fixture scene plus the picks its first frame records.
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
            // 0: every channel, with a camera tag.
            frame.pick_query(
                PickQuery::point(CENTRE, PickChannels::ALL)
                    .with_camera_generation(CAMERA_GENERATION),
            );
            // 1: a hover coalesces to the latest position.
            frame.pick_hover(CORNER);
            frame.pick_hover(CENTRE);
            // 2: a box over the cube.
            frame.pick_box([140.0, 80.0], [180.0, 120.0]);
            // 3: a box over the background.
            frame.pick_box([0.0, 0.0], [16.0, 16.0]);
            // 4: outside the view, with its own camera tag.
            frame.pick_query(
                PickQuery::point(OUTSIDE, PickChannels::ALL)
                    .with_camera_generation(OUTSIDE_CAMERA_GENERATION),
            );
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

/// The number of picks the probe records.
const PICK_COUNT: usize = 5;

#[test]
fn picking_answers_the_same_values_on_both_backends() {
    let software = sorted(pick_on_cpu());
    let wgpu = sorted(pick_on_wgpu());
    assert_eq!(wgpu.len(), PICK_COUNT, "{wgpu:?}");
    assert_eq!(software.len(), PICK_COUNT, "{software:?}");
    for (wgpu, software) in wgpu.iter().zip(&software) {
        assert_eq!(wgpu.id, software.id, "pick ids differ");
        assert_eq!(wgpu.position, software.position, "positions differ");
        assert_eq!(wgpu.kind, software.kind, "kinds differ");
        assert_eq!(wgpu.draw, software.draw, "the picked draws differ");
        assert_eq!(wgpu.draws, software.draws, "the box selections differ");
        assert_eq!(
            wgpu.camera_generation, software.camera_generation,
            "the camera tags differ"
        );
        assert_eq!(
            wgpu.depth.is_some(),
            software.depth.is_some(),
            "one backend answered a depth and the other did not"
        );
        if let (Some(wgpu), Some(software)) = (wgpu.depth, software.depth) {
            assert!(
                (wgpu - software).abs() <= 1.0e-3,
                "depths differ: {wgpu} vs {software}"
            );
        }
        assert_eq!(
            wgpu.normal.is_some(),
            software.normal.is_some(),
            "one backend answered a normal and the other did not"
        );
        if let (Some(wgpu), Some(software)) = (wgpu.normal, software.normal) {
            for axis in 0..3 {
                assert!(
                    (wgpu[axis] - software[axis]).abs() <= 0.02,
                    "normals differ: {wgpu:?} vs {software:?}"
                );
            }
        }
        assert_eq!(
            wgpu.uv.is_some(),
            software.uv.is_some(),
            "one backend answered a UV and the other did not"
        );
        if let (Some(wgpu), Some(software)) = (wgpu.uv, software.uv) {
            for axis in 0..2 {
                assert!(
                    (wgpu[axis] - software[axis]).abs() <= 1.0e-4,
                    "UVs differ: {wgpu:?} vs {software:?}"
                );
            }
        }
    }

    let point = &wgpu[0];
    assert_eq!(point.id, PickId(0));
    assert_eq!(point.kind, PickKind::Point);
    assert_eq!(point.draw, Some(DrawId(0)), "the centre is the cube");
    assert_eq!(point.camera_generation, Some(CAMERA_GENERATION));
    let depth = point.depth.expect("the point requested a depth");
    assert!(
        (0.0..=1.0).contains(&depth),
        "depth {depth} is outside 0..=1"
    );
    let normal = point.normal.expect("the point requested a normal");
    let length = (normal[0] * normal[0] + normal[1] * normal[1] + normal[2] * normal[2]).sqrt();
    assert!(
        (length - 1.0).abs() <= 0.02,
        "normal is not unit: {normal:?}"
    );
    assert!(point.uv.is_some(), "the point requested a UV");

    let hover = &wgpu[1];
    assert_eq!(hover.kind, PickKind::Hover);
    assert_eq!(
        hover.position, CENTRE,
        "the hover coalesced to its latest position"
    );
    assert_eq!(hover.draw, Some(DrawId(0)));
    assert!(hover.depth.is_none(), "a hover asks for ids only");

    let boxed = &wgpu[2];
    assert_eq!(
        boxed.kind,
        PickKind::Box {
            min: [140.0, 80.0],
            max: [180.0, 120.0]
        }
    );
    assert_eq!(boxed.draws, [DrawId(0)], "the box covers the cube");
    assert!(boxed.draw.is_none(), "a box fills `draws`, not `draw`");

    let empty = &wgpu[3];
    assert!(empty.draws.is_empty(), "the corner box covers no draw");

    let outside = &wgpu[4];
    assert_eq!(outside.position, OUTSIDE);
    assert_eq!(outside.draw, None);
    assert!(outside.depth.is_none() && outside.normal.is_none() && outside.uv.is_none());
    assert_eq!(
        outside.camera_generation,
        Some(OUTSIDE_CAMERA_GENERATION),
        "a stale answer still echoes the camera tag the frame asked with"
    );
}

/// The answers sorted by pick id.
fn sorted(results: Vec<PickResult>) -> Vec<PickResult> {
    let mut results = results;
    results.sort_by_key(|result| result.id.0);
    results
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
    while Instant::now() < deadline && answer_count(&results) < PICK_COUNT {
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
    assert_eq!(results.len(), PICK_COUNT, "{results:?}");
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
    while Instant::now() < deadline && answer_count(&results) < PICK_COUNT {
        now += 1.0 / 60.0;
        runtime.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    let results = results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    assert_eq!(results.len(), PICK_COUNT, "{results:?}");
    results
}

fn answer_count(results: &Arc<Mutex<Vec<PickResult>>>) -> usize {
    results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .len()
}
