//! Unit tests for the scene's private state machines. They are included as
//! `scene::tests` (see `src/scene.rs`) so they can reach the private
//! camera and shading types that an integration test in `tests/` could not.

use nsh_render_core::{PointerButton, PointerInput, PointerPhase};

use super::{Camera, PointerGesture, Shading};
use crate::protocol::{SHADING_MATERIAL, SHADING_NORMALS};

fn press(button: PointerButton, position: [f32; 2]) -> PointerInput {
    let mut pointer = PointerInput::new(PointerPhase::Down, position);
    pointer.button = Some(button);
    pointer
}

#[test]
fn shading_parses_its_prop_values_and_maps_to_the_shader() {
    assert_eq!(
        Shading::from_name(SHADING_MATERIAL),
        Some(Shading::Material)
    );
    assert_eq!(Shading::from_name(SHADING_NORMALS), Some(Shading::Normals));
    assert_eq!(Shading::from_name("wireframe"), None);
    assert_eq!(Shading::Material.shader_param(), 0.0);
    assert_eq!(Shading::Normals.shader_param(), 1.0);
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
