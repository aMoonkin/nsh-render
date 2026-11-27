//! Unit tests for the scene's private state machines and picking. They are
//! included as `scene::tests` (see `src/scene.rs`) so they can reach the
//! private camera, gesture and shading types.

use nsh_render::{
    Modifiers, PhysicalSize, PickResult, PointerButton, PointerInput, PointerPhase, RenderInput,
    RenderUpdate,
    scene::{Frame as DrawFrame, Scene as _, Shading as SceneShading, View},
};
use serde_json::{Value as JsonValue, json};

use super::{Camera, Picking, PointerGesture, Scene, Shading};
use crate::protocol::{
    COMMAND_RESET_CAMERA, CUBE, EVENT_CAMERA_CHANGE, EVENT_SELECTION_CHANGED, FIELD_IDS,
    SHADING_MATERIAL, SHADING_NORMALS,
};

fn press(button: PointerButton, position: [f32; 2]) -> PointerInput {
    let mut pointer = PointerInput::new(PointerPhase::Down, position);
    pointer.button = Some(button);
    pointer
}

/// A scene that has described one frame, so it knows the view clicks use.
fn ready_scene() -> (Scene, View) {
    ready_scene_with(Picking::Local)
}

fn ready_scene_with(picking: Picking) -> (Scene, View) {
    let mut scene = Scene::new(picking);
    let view = View::new(PhysicalSize::new(320, 240), 1.0);
    let mut frame = DrawFrame::new();
    scene
        .frame(&view, &mut frame)
        .expect("the scene describes a frame");
    (scene, view)
}

/// Applies one click: a plain left press and release at `position`.
fn click(scene: &mut Scene, position: [f32; 2]) {
    let mut down = press(PointerButton::Left, position);
    down.buttons.insert(PointerButton::Left);
    scene
        .update(RenderUpdate::Input(RenderInput::Pointer(down)))
        .expect("a pointer down applies");
    let mut up = PointerInput::new(PointerPhase::Up, position);
    up.button = Some(PointerButton::Left);
    scene
        .update(RenderUpdate::Input(RenderInput::Pointer(up)))
        .expect("a pointer up applies");
}

/// The latest `selectionChanged` ids, if one was emitted.
fn selection(scene: &mut Scene) -> Option<JsonValue> {
    scene
        .take_events()
        .into_iter()
        .rev()
        .find(|(name, _)| &**name == EVENT_SELECTION_CHANGED)
        .map(|(_, data)| data[FIELD_IDS].clone())
}

#[test]
fn shading_parses_its_prop_values_and_maps_to_the_vocabulary() {
    assert_eq!(
        Shading::from_name(SHADING_MATERIAL),
        Some(Shading::Material)
    );
    assert_eq!(Shading::from_name(SHADING_NORMALS), Some(Shading::Normals));
    assert_eq!(Shading::from_name("wireframe"), None);
    assert_eq!(Shading::Material.neutral(), SceneShading::Lambert);
    assert_eq!(Shading::Normals.neutral(), SceneShading::Flat);
}

#[test]
fn a_press_released_in_place_is_a_click() {
    let mut camera = Camera::default();
    camera.press(&press(PointerButton::Left, [10.0, 20.0]));
    assert!(camera.dragging());
    assert_eq!(camera.release(), Some([10.0, 20.0]));
    assert!(!camera.dragging());
}

#[test]
fn a_short_drag_stays_a_click() {
    let mut camera = Camera::default();
    camera.press(&press(PointerButton::Left, [10.0, 20.0]));
    assert!(!camera.drag([2.0, 0.0]));
    assert_eq!(
        camera.gesture,
        PointerGesture::PressPending {
            position: [10.0, 20.0],
            moved: 2.0,
        }
    );
    assert_eq!(camera.release(), Some([10.0, 20.0]));
}

#[test]
fn a_drag_past_the_threshold_starts_an_orbit() {
    let mut camera = Camera::default();
    camera.press(&press(PointerButton::Left, [10.0, 20.0]));
    let yaw = camera.yaw;
    assert!(camera.drag([10.0, 0.0]));
    assert_eq!(camera.gesture, PointerGesture::Orbit);
    assert!(camera.yaw < yaw);
    assert_eq!(camera.release(), None);
}

#[test]
fn alt_left_orbits_immediately() {
    let mut camera = Camera::default();
    let mut down = press(PointerButton::Left, [10.0, 20.0]);
    down.modifiers.alt = true;
    camera.press(&down);
    assert_eq!(camera.gesture, PointerGesture::Orbit);
    assert_eq!(camera.release(), None);
}

#[test]
fn the_middle_and_right_buttons_pan() {
    for button in [PointerButton::Middle, PointerButton::Right] {
        let mut camera = Camera::default();
        camera.press(&press(button, [0.0, 0.0]));
        assert_eq!(camera.gesture, PointerGesture::Pan);
        assert_eq!(camera.release(), None);
    }
}

#[test]
fn a_cancel_ends_the_interaction() {
    let mut camera = Camera::default();
    camera.press(&press(PointerButton::Left, [0.0, 0.0]));
    camera.cancel();
    assert_eq!(camera.gesture, PointerGesture::Idle);
    assert_eq!(camera.release(), None);
}

#[test]
fn clicking_the_cube_selects_it_with_a_cpu_ray() {
    let (mut scene, _) = ready_scene();
    click(&mut scene, [160.0, 120.0]);
    assert!(scene.selected);
    assert_eq!(selection(&mut scene), Some(json!([CUBE])));
}

#[test]
fn clicking_empty_space_clears_the_selection() {
    let (mut scene, _) = ready_scene();
    click(&mut scene, [4.0, 4.0]);
    assert!(!scene.selected);
    assert_eq!(selection(&mut scene), Some(json!([])));
}

#[test]
fn a_click_is_held_until_the_first_view_is_known() {
    let mut scene = Scene::new(Picking::Local);
    click(&mut scene, [160.0, 120.0]);
    assert!(selection(&mut scene).is_none(), "no view was known yet");

    let view = View::new(PhysicalSize::new(320, 240), 1.0);
    let mut frame = DrawFrame::new();
    scene.frame(&view, &mut frame).expect("a frame applies");
    assert!(scene.selected);
    assert_eq!(selection(&mut scene), Some(json!([CUBE])));
}

#[test]
fn a_runtime_click_is_recorded_as_a_pick_on_the_next_frame() {
    let (mut scene, view) = ready_scene_with(Picking::Runtime);
    click(&mut scene, [160.0, 120.0]);
    assert!(
        selection(&mut scene).is_none(),
        "the runtime has not answered yet"
    );

    let mut frame = DrawFrame::new();
    scene.frame(&view, &mut frame).expect("a frame applies");
    let picks = frame.picks();
    assert_eq!(picks.len(), 1, "the click became one pick");
    assert_eq!(picks[0].position, [160.0, 120.0]);
    let cube = scene.cube_draw.expect("the frame drew the cube");

    scene.picked(PickResult {
        request_id: picks[0].request_id,
        position: picks[0].position,
        draw: Some(cube),
    });
    assert!(scene.selected);
    assert_eq!(selection(&mut scene), Some(json!([CUBE])));
}

#[test]
fn a_runtime_answer_off_the_cube_clears_the_selection() {
    let (mut scene, view) = ready_scene_with(Picking::Runtime);
    click(&mut scene, [4.0, 4.0]);
    let mut frame = DrawFrame::new();
    scene.frame(&view, &mut frame).expect("a frame applies");
    let pick = frame.picks()[0];

    scene.picked(PickResult {
        request_id: pick.request_id,
        position: pick.position,
        draw: None,
    });
    assert!(!scene.selected);
    assert_eq!(selection(&mut scene), Some(json!([])));
}

#[test]
fn the_ray_uses_the_current_camera() {
    let (mut scene, _) = ready_scene();
    // Pan the camera target far above the cube: the centre ray now passes
    // over it even though the click position did not change.
    scene.camera.target.y += 50.0;
    scene.camera.update();
    click(&mut scene, [160.0, 120.0]);
    assert!(!scene.selected, "the cube left the view with the camera");
}

#[test]
fn resetting_the_camera_emits_camera_change() {
    let (mut scene, _) = ready_scene();
    scene
        .update(RenderUpdate::Command {
            name: std::sync::Arc::from(COMMAND_RESET_CAMERA),
            args: json!({}),
        })
        .expect("a command applies");
    let events = scene.take_events();
    assert!(
        events
            .iter()
            .any(|(name, _)| &**name == EVENT_CAMERA_CHANGE)
    );
}

#[test]
fn scrolling_zooms_and_emits_camera_change() {
    let (mut scene, _) = ready_scene();
    let distance = scene.camera.distance;
    scene
        .update(RenderUpdate::Input(RenderInput::Scroll {
            position: [160.0, 120.0],
            delta: [0.0, 10.0],
            precise: true,
            modifiers: Modifiers::default(),
        }))
        .expect("a scroll applies");
    assert!(
        scene.camera.distance < distance,
        "a positive wheel delta zooms in"
    );
    let events = scene.take_events();
    assert!(
        events
            .iter()
            .any(|(name, _)| &**name == EVENT_CAMERA_CHANGE)
    );
}

/// A headless wgpu worker over the demo scene: the same adapter and worker a
/// native viewport drives, on a device domain with no window. It exercises
/// runtime picking (the id pass and its asynchronous texel readback) and the
/// event drain end to end.
#[cfg(not(target_arch = "wasm32"))]
mod worker {
    use std::{
        sync::{Arc, Mutex},
        thread,
        time::{Duration, Instant},
    };

    use nsh_render::{
        EventSink, FrameOutlet, FrameSink, PhysicalSize, PointerButton, PointerInput, PointerPhase,
        RenderEvent, RenderInput, RenderUpdate, Runtime as _,
        backend::{NeutralScene, WgpuDeviceDomain, WgpuHandle, WgpuOptions, WgpuRuntime},
    };
    use serde_json::Value as JsonValue;

    use super::{Picking, Scene};
    use crate::protocol::{CUBE, EVENT_CAMERA_CHANGE, EVENT_SELECTION_CHANGED, FIELD_IDS};

    struct Rig {
        runtime: WgpuRuntime<NeutralScene<Scene>>,
        events: Arc<Mutex<Vec<(String, JsonValue)>>>,
        handle: WgpuHandle,
    }

    impl Rig {
        fn spawn() -> Self {
            let domain = WgpuDeviceDomain::new(WgpuOptions {
                allow_software_adapter: true,
                ..Default::default()
            });
            let runtime = WgpuRuntime::neutral(domain);
            let events = Arc::new(Mutex::new(Vec::new()));
            let frame_sink: FrameSink = Arc::new(|_| {});
            let event_sink: EventSink = {
                let events = events.clone();
                Arc::new(move |event| {
                    if let RenderEvent::Business { name, data } = event {
                        events
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .push((name.to_string(), data));
                    }
                })
            };
            let handle = runtime.spawn(
                NeutralScene::new(Scene::new(Picking::Runtime)),
                FrameOutlet::new(frame_sink),
                event_sink,
            );
            handle.resize(PhysicalSize::new(320, 240));
            handle.set_scale_factor(1.0);
            Self {
                runtime,
                events,
                handle,
            }
        }

        /// The latest event with `name`, if one arrived.
        fn event(&self, name: &str) -> Option<JsonValue> {
            self.events
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .iter()
                .rev()
                .find(|(event, _)| event == name)
                .map(|(_, data)| data.clone())
        }

        /// Sends updates and ticks the worker until `expect` holds.
        fn until(&self, updates: &[RenderUpdate], expect: impl Fn(&Rig) -> bool, what: &str) {
            for update in updates {
                self.handle.update(update.clone());
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut now = 0.0_f64;
            while Instant::now() < deadline {
                now += 1.0 / 60.0;
                self.runtime.tick(now, 1.0 / 60.0);
                thread::sleep(Duration::from_millis(8));
                if expect(self) {
                    return;
                }
            }
            panic!("no {what} within 5 s");
        }

        fn click(&self, position: [f32; 2]) -> JsonValue {
            let mut down = PointerInput::new(PointerPhase::Down, position);
            down.button = Some(PointerButton::Left);
            down.buttons.insert(PointerButton::Left);
            let mut up = PointerInput::new(PointerPhase::Up, position);
            up.button = Some(PointerButton::Left);
            self.until(
                &[
                    RenderUpdate::Input(RenderInput::Pointer(down)),
                    RenderUpdate::Input(RenderInput::Pointer(up)),
                ],
                |rig| rig.event(EVENT_SELECTION_CHANGED).is_some(),
                &format!("{EVENT_SELECTION_CHANGED} for a click at {position:?}"),
            );
            self.event(EVENT_SELECTION_CHANGED)
                .expect("the selection event arrived")[FIELD_IDS]
                .clone()
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.handle.shutdown();
        }
    }

    #[test]
    fn clicking_the_cube_selects_it_through_the_runtime() {
        let rig = Rig::spawn();
        let ids = rig.click([160.0, 120.0]);
        assert_eq!(
            ids,
            JsonValue::from(vec![CUBE]),
            "the viewport centre is the cube"
        );
    }

    #[test]
    fn clicking_empty_space_clears_the_selection() {
        let rig = Rig::spawn();
        let ids = rig.click([4.0, 4.0]);
        assert_eq!(
            ids,
            JsonValue::from(Vec::<String>::new()),
            "the corner is background"
        );
    }

    #[test]
    fn middle_drag_pans_and_emits_camera_change() {
        let rig = Rig::spawn();
        let mut down = PointerInput::new(PointerPhase::Down, [160.0, 120.0]);
        down.button = Some(PointerButton::Middle);
        down.buttons.insert(PointerButton::Middle);
        let mut drag = PointerInput::new(PointerPhase::Move, [200.0, 120.0]);
        drag.delta = [40.0, 0.0];
        drag.buttons.insert(PointerButton::Middle);
        rig.until(
            &[
                RenderUpdate::Input(RenderInput::Pointer(down)),
                RenderUpdate::Input(RenderInput::Pointer(drag)),
            ],
            |rig| rig.event(EVENT_CAMERA_CHANGE).is_some(),
            &format!("{EVENT_CAMERA_CHANGE} for a middle drag"),
        );
    }
}
