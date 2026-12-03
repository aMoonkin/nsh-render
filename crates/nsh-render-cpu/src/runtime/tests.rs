//! Picking tests for the software runtime: the answers come from the id
//! buffer the worker rasterises for a frame that owes a pick.

mod host_targets;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use nsh_render_core::{
    EventSink, FrameClock, FrameKinds, FrameOutlet, FrameSink, PhysicalSize, PresentMode,
    RenderError, RenderUpdate, Renderer as _, SourceCapabilities, ViewBinding,
};
use nsh_render_runtime::{RenderOptions, Runtime as _, RuntimeSource, ViewHandle};
use nsh_render_scene::{
    DrawId, Frame as DrawFrame, Material, Mesh, PickId, PickKind, PickResult, Scene, Shading, View,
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
    picks: Vec<[f32; 2]>,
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
        for position in &self.picks {
            frame.pick(*position);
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
    fn spawn(mesh: Mesh, picks: Vec<[f32; 2]>) -> Self {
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
    let rig = Rig::spawn(full_view(), vec![[160.0, 120.0]]);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");

    let draws = rig.probe.draws();
    let results = rig.probe.results();
    assert_eq!(draws, [DrawId(0)], "the frame hands out the first draw id");
    assert_eq!(
        results,
        [PickResult {
            id: PickId(0),
            position: [160.0, 120.0],
            kind: PickKind::Point,
            draw: Some(draws[0]),
            draws: Vec::new(),
            depth: None,
            normal: None,
            uv: None,
            camera_generation: None,
        }],
        "the first frame's first pick is id 0"
    );
}

#[test]
fn a_pick_on_the_background_answers_none() {
    // The mesh covers the left half only; the pick is on the right.
    let rig = Rig::spawn(left_half(), vec![[240.0, 120.0]]);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");
    assert_eq!(rig.probe.results()[0].draw, None);
}

#[test]
fn a_pick_outside_the_view_answers_none() {
    let rig = Rig::spawn(full_view(), vec![[-1.0, 120.0], [320.0, 120.0]]);
    rig.tick_until(|probe| probe.results().len() == 2, "both pick answers");
    let results = rig.probe.results();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].draw, None, "a negative x is outside the view");
    assert_eq!(results[1].draw, None, "x == width is outside the view");
}

#[test]
fn two_picks_in_one_frame_answer_both() {
    let rig = Rig::spawn(full_view(), vec![[160.0, 120.0], [16.0, 16.0]]);
    rig.tick_until(|probe| probe.results().len() == 2, "both pick answers");
    let results = rig.probe.results();
    assert_eq!(
        results
            .iter()
            .map(|result| (result.id, result.draw))
            .collect::<Vec<_>>(),
        [(PickId(0), Some(DrawId(0))), (PickId(1), Some(DrawId(0)))]
    );
}

#[test]
fn a_scaled_view_converts_logical_points_to_texels() {
    // The view is 320x240 physical at scale 2, so 160x120 logical: the
    // centre is (80, 60), which lands on texel (160, 120).
    let rig = Rig::spawn(full_view(), vec![[80.0, 60.0]]);
    rig.handle.set_scale_factor(2.0);
    rig.tick_until(|probe| !probe.results().is_empty(), "the pick answer");
    assert_eq!(rig.probe.results()[0].draw, Some(DrawId(0)));

    let off = Rig::spawn(full_view(), vec![[180.0, 60.0]]);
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
    let rig = Rig::spawn(full_view(), vec![[160.0, 120.0]]);
    rig.handle.set_visible(false);
    // The scene records the pick in `frame`, which the worker reaches on
    // this update's turn; a hidden view gets no ticks.
    rig.handle.update(RenderUpdate::Prop {
        name: Arc::from("noop"),
        value: None,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && rig.probe.results().is_empty() {
        std::thread::sleep(Duration::from_millis(5));
    }
    let results = rig.probe.results();
    assert_eq!(results.len(), 1, "the pick is answered once");
    assert_eq!(results[0].id, PickId(0));
    assert_eq!(results[0].draw, None, "a hidden view cannot draw a frame");
    assert_eq!(rig.probe.frames(), 0, "a hidden view delivers no pixels");
}

/// A scene counting its frames and the prop names it heard, for the
/// renderer interface test.
struct CountingScene {
    frames: Arc<Mutex<usize>>,
    heard: Arc<Mutex<Vec<String>>>,
}

impl Scene for CountingScene {
    fn update(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
        if let RenderUpdate::Prop { name, .. } = update {
            self.heard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(name.to_string());
        }
        Ok(())
    }

    fn frame(&mut self, _view: &View, _frame: &mut DrawFrame) -> Result<(), RenderError> {
        *self.frames.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        Ok(())
    }
}

#[test]
fn a_scene_driven_runtime_reaches_the_frame_source_interface() {
    let frames = Arc::new(Mutex::new(0));
    let heard = Arc::new(Mutex::new(Vec::new()));
    let source = RuntimeSource::new(
        CpuRuntime::<CountingScene>::new(RenderOptions::default()),
        SourceCapabilities::default(),
        {
            let frames = frames.clone();
            let heard = heard.clone();
            move || CountingScene {
                frames: frames.clone(),
                heard: heard.clone(),
            }
        },
    );
    // The declaration: a scene-driven source is always driven, and the
    // software backend offers the portable readback capabilities.
    assert_eq!(source.clock(), FrameClock::Driven);
    let capabilities = source.capabilities();
    assert!(capabilities.kinds.contains(FrameKinds::READBACK));
    assert_eq!(capabilities.preferred, PresentMode::Readback);

    // A host attaches a view: frames, the control channel and the scene's
    // update channel all flow through the interface, never naming the runtime.
    let presented = Arc::new(Mutex::new(0));
    let frames_sink: FrameSink = {
        let presented = presented.clone();
        Arc::new(move |_| {
            *presented.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        })
    };
    let events: EventSink = Arc::new(|_| {});
    let attached = source.attach(ViewBinding {
        outlet: FrameOutlet::new(frames_sink),
        events,
        size: SIZE,
        scale: 1.0,
        targets: None,
    });
    let updates = attached
        .updates
        .expect("a scene-driven source carries the scene's updates");
    updates(RenderUpdate::Prop {
        name: Arc::from("theme"),
        value: None,
    });

    // The host drives the source's clock, never the runtime's.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut now = 0.0_f64;
    let presented_count =
        |presented: &Arc<Mutex<usize>>| *presented.lock().unwrap_or_else(|e| e.into_inner());
    while Instant::now() < deadline {
        now += 1.0 / 60.0;
        source.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
        let heard_any = !heard.lock().unwrap_or_else(|e| e.into_inner()).is_empty();
        if presented_count(&presented) > 0 && heard_any {
            break;
        }
    }
    assert!(
        presented_count(&presented) > 0,
        "the attached view presented a frame"
    );
    assert_eq!(
        heard.lock().unwrap_or_else(|e| e.into_inner()).as_slice(),
        ["theme"],
        "the scene heard the update the sink carried"
    );

    // A hidden view receives no work: the source stops ticking its worker.
    attached.view.set_visible(false);
    std::thread::sleep(Duration::from_millis(50));
    let before = presented_count(&presented);
    for _ in 0..10 {
        now += 1.0 / 60.0;
        source.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        presented_count(&presented),
        before,
        "a hidden view presents nothing"
    );
    attached.view.shutdown();
}
