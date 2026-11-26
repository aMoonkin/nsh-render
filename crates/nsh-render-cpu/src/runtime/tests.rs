//! Picking tests for the software runtime: the answers come from the id
//! buffer the worker rasterises for a frame that owes a pick.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nsh_render_core::{
    DrawId, EventSink, FrameOutlet, FrameSink, PhysicalSize, PickResult, RenderError,
    RenderOptions, Runtime as _, SceneUpdate, ViewHandle,
    scene::{Frame as DrawFrame, Material, Mesh, Scene, Shading, View},
};

use super::{CpuHandle, CpuRuntime};

const SIZE: PhysicalSize = PhysicalSize {
    width: 320,
    height: 240,
};

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// A triangle covering the whole view at depth 0.5 in clip space.
fn full_view() -> Mesh {
    Mesh::new(
        &[[-1.0, -1.0, 0.5], [3.0, -1.0, 0.5], [-1.0, 3.0, 0.5]],
        &[],
        &[0, 1, 2],
    )
}

/// A triangle covering only the view's left half.
fn left_half() -> Mesh {
    Mesh::new(
        &[[-1.0, -1.0, 0.5], [0.0, -1.0, 0.5], [-1.0, 1.0, 0.5]],
        &[],
        &[0, 1, 2],
    )
}

/// What the scene observed, shared with the test.
#[derive(Default)]
struct Probe {
    results: Mutex<Vec<PickResult>>,
    draws: Mutex<Vec<DrawId>>,
    frames: Mutex<usize>,
}

impl Probe {
    fn results(&self) -> Vec<PickResult> {
        self.results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn draws(&self) -> Vec<DrawId> {
        self.draws.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn frames(&self) -> usize {
        *self.frames.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Draws one mesh, records the frame's picks, and collects the answers.
struct PickScene {
    probe: Arc<Probe>,
    mesh: Mesh,
    picks: Vec<(u64, [f32; 2])>,
}

impl Scene for PickScene {
    fn frame(&mut self, _view: &View, frame: &mut DrawFrame) -> Result<(), RenderError> {
        let id = frame.draw(
            &self.mesh,
            &Material {
                base_color: [1.0, 0.0, 0.0, 1.0],
                shading: Shading::Flat,
            },
            IDENTITY,
        );
        self.probe
            .draws
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(id);
        for (request_id, position) in &self.picks {
            frame.pick(*request_id, *position);
        }
        Ok(())
    }

    fn picked(&mut self, result: PickResult) {
        self.probe
            .results
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(result);
    }
}

struct Rig {
    runtime: CpuRuntime<PickScene>,
    handle: CpuHandle,
    probe: Arc<Probe>,
}

impl Rig {
    fn spawn(mesh: Mesh, picks: Vec<(u64, [f32; 2])>) -> Self {
        let runtime = CpuRuntime::new(RenderOptions::default());
        let probe = Arc::new(Probe::default());
        let frames: FrameSink = {
            let probe = probe.clone();
            Arc::new(move |_| {
                *probe.frames.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            })
        };
        let events: EventSink = Arc::new(|_| {});
        let handle = runtime.spawn(
            PickScene {
                probe: probe.clone(),
                mesh,
                picks,
            },
            FrameOutlet::new(frames),
            events,
        );
        handle.resize(SIZE);
        handle.set_scale_factor(1.0);
        Self {
            runtime,
            handle,
            probe,
        }
    }

    /// Ticks until `condition` holds, panicking with `what` after 5 s.
    fn tick_until(&self, condition: impl Fn(&Probe) -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut now = 0.0_f64;
        while Instant::now() < deadline {
            now += 1.0 / 60.0;
            self.runtime.tick(now, 1.0 / 60.0);
            std::thread::sleep(Duration::from_millis(5));
            if condition(&self.probe) {
                return;
            }
        }
        panic!("no {what} within 5 s");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

#[test]
fn a_pick_on_a_draw_answers_the_id_the_draw_got() {
    let rig = Rig::spawn(full_view(), vec![(11, [160.0, 120.0])]);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");

    let draws = rig.probe.draws();
    let results = rig.probe.results();
    assert_eq!(draws, [DrawId(0)], "the frame hands out the first id");
    assert_eq!(
        results,
        [PickResult {
            request_id: 11,
            position: [160.0, 120.0],
            draw: Some(draws[0]),
        }]
    );
}

#[test]
fn a_pick_on_the_background_answers_none() {
    // The mesh covers the left half only; the pick is on the right.
    let rig = Rig::spawn(left_half(), vec![(3, [240.0, 120.0])]);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");
    assert_eq!(rig.probe.results()[0].draw, None);
}

#[test]
fn a_pick_outside_the_view_answers_none() {
    let rig = Rig::spawn(full_view(), vec![(4, [-1.0, 120.0]), (5, [320.0, 120.0])]);
    rig.tick_until(|probe| probe.results().len() == 2, "both pick answers");
    let results = rig.probe.results();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].draw, None, "a negative x is outside the view");
    assert_eq!(results[1].draw, None, "x == width is outside the view");
}

#[test]
fn two_picks_in_one_frame_answer_both() {
    let rig = Rig::spawn(full_view(), vec![(7, [160.0, 120.0]), (8, [16.0, 16.0])]);
    rig.tick_until(|probe| probe.results().len() == 2, "both pick answers");
    let results = rig.probe.results();
    assert_eq!(
        results
            .iter()
            .map(|result| (result.request_id, result.draw))
            .collect::<Vec<_>>(),
        [(7, Some(DrawId(0))), (8, Some(DrawId(0)))]
    );
}

#[test]
fn a_scaled_view_converts_logical_points_to_texels() {
    // The view is 320x240 physical at scale 2, so 160x120 logical: the
    // centre is (80, 60), which lands on texel (160, 120).
    let rig = Rig::spawn(full_view(), vec![(9, [80.0, 60.0])]);
    rig.handle.set_scale_factor(2.0);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");
    assert_eq!(rig.probe.results()[0].draw, Some(DrawId(0)));

    let off = Rig::spawn(full_view(), vec![(10, [180.0, 60.0])]);
    off.handle.set_scale_factor(2.0);
    off.tick_until(|probe| !probe.results().is_empty(), "the pick answer");
    assert_eq!(
        off.probe.results()[0].draw,
        None,
        "180 logical points are past the 160-point view"
    );
}

#[test]
fn a_hidden_view_answers_none_instead_of_nothing() {
    let rig = Rig::spawn(full_view(), vec![(21, [160.0, 120.0])]);
    rig.handle.set_visible(false);
    // The scene records the pick in `frame`, which the worker reaches on
    // this update's turn; a hidden view gets no ticks.
    rig.handle.update(SceneUpdate::Prop {
        name: Arc::from("noop"),
        value: None,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && rig.probe.results().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let results = rig.probe.results();
    assert_eq!(results.len(), 1, "the pick is answered once");
    assert_eq!(results[0].request_id, 21);
    assert_eq!(results[0].draw, None, "a hidden view cannot draw a frame");
    assert_eq!(rig.probe.frames(), 0, "a hidden view delivers no pixels");
}
