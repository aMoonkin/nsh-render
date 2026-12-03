//! A line in front of a cube hides the cube from a pick on every backend.
//!
//! The fixture draws the cube-on-a-grid scene and one extra line whose two
//! endpoints project exactly onto the screen pixels `(150, 100)` and
//! `(170, 100)` at a distance well in front of the cube's near face. The
//! pick at `(160, 100)` therefore lands on the line, not the cube.
//!
//! The CPU rasteriser clears the texel's id (and its auxiliary channels);
//! the 1× wgpu id pass shares the colour depth, where the line already
//! wrote; the multisampled wgpu id pass draws the lines into its own depth.
//! All three must answer `draw: None`.
//!
//! macOS only: the wgpu half needs a real adapter.

#![cfg(target_os = "macos")]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nsh_render_core::{EventSink, FrameOutlet, FrameSink, RenderError};
use nsh_render_cpu::CpuRuntime;
use nsh_render_runtime::{RenderOptions, Runtime as _, ViewHandle};
use nsh_render_scene::{
    DrawId, Frame as SceneFrame, Lines, PickChannels, PickQuery, PickResult, Scene, View,
};
use nsh_render_wgpu::{NeutralScene, TargetPreference, WgpuDeviceDomain, WgpuOptions, WgpuRuntime};

#[path = "../../nsh-render-cpu/tests/support/scene.rs"]
mod fixture;

use fixture::{CubeOnGrid, SIZE};

/// The cube's centre on screen, where the extra line crosses in front.
const CENTRE: [f32; 2] = [160.0, 100.0];

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// The fixture plus one line between the camera and the cube.
struct LineProbe {
    inner: CubeOnGrid,
    line: Lines,
    recorded: bool,
    results: Arc<Mutex<Vec<PickResult>>>,
}

impl LineProbe {
    fn new(results: Arc<Mutex<Vec<PickResult>>>) -> Self {
        // Both endpoints sit on the rays through screen coordinates
        // `(150.25, 100.25)` and `(170.25, 100.25)` at 2.5 units from the
        // same camera `CubeOnGrid` uses: closer than the cube's near face
        // (roughly 4.7 units), so the line occludes the centre pick. The
        // quarter-pixel offsets keep the line on row/column 100/160 under
        // both the software rasteriser's rounded coordinates and the GPU's
        // pixel-centre sampling.
        let line = Lines::new(&[[2.5393, 1.9553, -2.0922], [2.4028, 1.9553, -2.2480]]);
        Self {
            inner: CubeOnGrid::new(),
            line,
            recorded: false,
            results,
        }
    }
}

impl Scene for LineProbe {
    fn frame(&mut self, view: &View, frame: &mut SceneFrame) -> Result<(), RenderError> {
        self.inner.frame(view, frame)?;
        frame.draw_lines(&self.line, [1.0, 1.0, 1.0, 1.0], IDENTITY);
        if !self.recorded {
            self.recorded = true;
            frame.pick_query(PickQuery::point(CENTRE, PickChannels::ID));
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
fn a_line_in_front_of_a_cube_hides_it_from_a_pick_on_every_backend() {
    let cpu = pick_on_cpu();
    let wgpu_1x = pick_on_wgpu(TargetPreference {
        sample_count: 1,
        ..Default::default()
    });
    let wgpu_msaa = pick_on_wgpu(TargetPreference {
        sample_count: 4,
        ..Default::default()
    });
    for (name, result) in [
        ("cpu", &cpu),
        ("wgpu 1x", &wgpu_1x),
        ("wgpu msaa", &wgpu_msaa),
    ] {
        assert_eq!(
            result.draw, None,
            "{name} picked the cube through a line in front of it"
        );
        assert_eq!(
            result.draw, cpu.draw,
            "{name} disagreed with the software backend"
        );
        assert!(
            result.draw != Some(DrawId(0)),
            "{name} reported the cube under the line"
        );
    }
}

fn answer(results: &Arc<Mutex<Vec<PickResult>>>) -> Option<PickResult> {
    results
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .first()
        .cloned()
}

fn pick_on_cpu() -> PickResult {
    let runtime = CpuRuntime::new(RenderOptions::default());
    let results = Arc::new(Mutex::new(Vec::new()));
    let frames: FrameSink = Arc::new(|_| {});
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(
        LineProbe::new(results.clone()),
        FrameOutlet::new(frames),
        events,
    );
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut now = 0.0_f64;
    while Instant::now() < deadline && answer(&results).is_none() {
        now += 1.0 / 60.0;
        runtime.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    answer(&results).expect("the software backend answered the line pick")
}

fn pick_on_wgpu(target: TargetPreference) -> PickResult {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        target,
        ..Default::default()
    });
    let runtime = WgpuRuntime::<NeutralScene<LineProbe>>::neutral(domain.clone());
    let results = Arc::new(Mutex::new(Vec::new()));
    let frames: FrameSink = Arc::new(|_| {});
    let errors = Arc::new(Mutex::new(Vec::new()));
    let events: EventSink = {
        let errors = errors.clone();
        Arc::new(move |event| {
            if let nsh_render_core::RenderEvent::Error(error) = event {
                errors
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(error);
            }
        })
    };
    let handle = runtime.spawn(
        NeutralScene::new(LineProbe::new(results.clone())),
        FrameOutlet::new(frames),
        events,
    );
    handle.resize(SIZE);
    handle.set_scale_factor(1.0);
    handle.set_continuous(true);
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut now = 0.0_f64;
    while Instant::now() < deadline && answer(&results).is_none() {
        now += 1.0 / 60.0;
        domain.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.shutdown();
    let errors = errors.lock().unwrap_or_else(|poison| poison.into_inner());
    assert!(errors.is_empty(), "the wgpu worker reported {errors:?}");
    let granted = domain.capabilities().sample_count;
    eprintln!("line pick parity: granted {granted} samples");
    answer(&results).expect("the wgpu backend answered the line pick")
}
