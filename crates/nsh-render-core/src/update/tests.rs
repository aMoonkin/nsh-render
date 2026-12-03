use serde_json::Value as JsonValue;

use super::*;
use crate::input::{
    ButtonMask, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId, PointerInput,
    RenderInput, TextPhase,
};

fn pointer(phase: PointerPhase, x: f32, dx: f32) -> RenderUpdate {
    let mut input = PointerInput::new(phase, [x, 20.0]);
    input.delta = [dx, 1.0];
    RenderUpdate::Input(RenderInput::Pointer(input))
}

fn held(button: PointerButton) -> ButtonMask {
    let mut mask = ButtonMask::NONE;
    mask.insert(button);
    mask
}

fn pointer_with(
    button: Option<PointerButton>,
    buttons: ButtonMask,
    modifiers: Modifiers,
    pointer: PointerId,
    device: PointerDevice,
) -> RenderUpdate {
    RenderUpdate::Input(RenderInput::Pointer(PointerInput {
        phase: PointerPhase::Move,
        position: [10.0, 20.0],
        delta: [2.0, 1.0],
        button,
        buttons,
        modifiers,
        pointer,
        device,
        pressure: 0.0,
        tilt: [0.0, 0.0],
    }))
}

fn alt() -> Modifiers {
    Modifiers {
        alt: true,
        ..Modifiers::default()
    }
}

#[test]
fn adjacent_pointer_moves_coalesce_without_losing_distance() {
    let mut queue = UpdateQueue::default();
    queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
    queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
    assert_eq!(queue.len(), 1);
    let drained = queue.drain();
    let [RenderUpdate::Input(RenderInput::Pointer(input))] = drained.as_slice() else {
        panic!("one pointer move remains");
    };
    assert_eq!(input.position, [14.0, 20.0]);
    assert_eq!(input.delta, [6.0, 2.0]);
}

#[test]
fn moves_of_one_drag_coalesce_and_take_the_latest_pressure() {
    let mut queue = UpdateQueue::default();
    queue
        .push(pointer_with(
            None,
            held(PointerButton::Left),
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    let mut latest = PointerInput::new(PointerPhase::Move, [16.0, 24.0]);
    latest.delta = [4.0, 2.0];
    latest.buttons = held(PointerButton::Left);
    latest.pressure = 0.5;
    latest.tilt = [0.25, -0.5];
    queue
        .push(RenderUpdate::Input(RenderInput::Pointer(latest)))
        .unwrap();
    assert_eq!(queue.len(), 1);
    let drained = queue.drain();
    let [RenderUpdate::Input(RenderInput::Pointer(input))] = drained.as_slice() else {
        panic!("one pointer move remains");
    };
    assert_eq!(input.position, [16.0, 24.0]);
    assert_eq!(input.delta, [6.0, 3.0]);
    assert_eq!(input.pressure, 0.5);
    assert_eq!(input.tilt, [0.25, -0.5]);
}

#[test]
fn moves_with_different_held_buttons_do_not_coalesce() {
    let mut queue = UpdateQueue::default();
    queue
        .push(pointer_with(
            None,
            held(PointerButton::Left),
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    queue
        .push(pointer_with(
            None,
            held(PointerButton::Right),
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    assert_eq!(queue.len(), 2);
}

#[test]
fn moves_with_different_modifiers_do_not_coalesce() {
    let mut queue = UpdateQueue::default();
    queue
        .push(pointer_with(
            None,
            held(PointerButton::Left),
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    queue
        .push(pointer_with(
            None,
            held(PointerButton::Left),
            alt(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    assert_eq!(queue.len(), 2);
}

#[test]
fn moves_of_different_pointers_or_devices_do_not_coalesce() {
    let mut queue = UpdateQueue::default();
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(1),
            PointerDevice::Touch,
        ))
        .unwrap();
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(1),
            PointerDevice::Pen,
        ))
        .unwrap();
    // Two touch contacts of one device are still two pointers.
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(2),
            PointerDevice::Touch,
        ))
        .unwrap();
    assert_eq!(queue.len(), 4);
}

#[test]
fn hover_moves_with_no_button_coalesce_per_pointer() {
    let mut queue = UpdateQueue::default();
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    queue
        .push(pointer_with(
            None,
            ButtonMask::NONE,
            Modifiers::default(),
            PointerId(0),
            PointerDevice::Mouse,
        ))
        .unwrap();
    assert_eq!(queue.len(), 1, "two hover samples of one pointer fold");
    let drained = queue.drain();
    let [RenderUpdate::Input(RenderInput::Pointer(input))] = drained.as_slice() else {
        panic!("one hover move remains");
    };
    assert_eq!(input.buttons, ButtonMask::NONE);
    assert_eq!(input.position, [10.0, 20.0]);
    assert_eq!(
        input.delta,
        [4.0, 2.0],
        "the distance travelled accumulates"
    );
}

#[test]
fn an_adjacent_camera_generation_keeps_only_the_latest() {
    let mut queue = UpdateQueue::default();
    queue.push(RenderUpdate::CameraGeneration(4)).unwrap();
    queue.push(RenderUpdate::CameraGeneration(9)).unwrap();
    assert_eq!(queue.len(), 1);
    let drained = queue.drain();
    assert_eq!(drained[0].camera_generation(), Some(9));
    assert_eq!(drained[0].prop("cameraGeneration"), None);
    // A pointer move between two tags is a barrier, like any other event.
    queue.push(RenderUpdate::CameraGeneration(1)).unwrap();
    queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
    queue.push(RenderUpdate::CameraGeneration(2)).unwrap();
    assert_eq!(queue.len(), 3);
    assert_eq!(drained[0].camera_generation(), Some(9));
    assert_eq!(
        RenderUpdate::CameraGeneration(7).animated_number("x"),
        None,
        "a generation is not an animated number"
    );
}

#[test]
fn text_phases_never_coalesce_even_when_identical() {
    let mut queue = UpdateQueue::default();
    for phase in [
        TextPhase::Preedit { cursor: Some(1) },
        TextPhase::Preedit { cursor: Some(2) },
        TextPhase::Commit,
        TextPhase::Cancel,
    ] {
        queue
            .push(RenderUpdate::Input(RenderInput::Text {
                text: "か".to_owned(),
                composition: phase,
            }))
            .unwrap();
    }
    assert_eq!(queue.len(), 4, "every text phase is its own event");
}

#[test]
fn keys_focus_and_gestures_are_barriers_to_coalescing() {
    use crate::input::{GesturePhase, RenderInput};
    for barrier in [
        RenderUpdate::Input(RenderInput::Key {
            phase: KeyPhase::Down,
            key: Key::Space,
            modifiers: Modifiers::default(),
        }),
        RenderUpdate::Input(RenderInput::Focus { focused: true }),
        RenderUpdate::Input(RenderInput::Pinch {
            phase: GesturePhase::Change,
            position: [0.0, 0.0],
            magnification: 0.1,
            rotation: 0.0,
        }),
        RenderUpdate::Input(RenderInput::Text {
            text: "a".to_owned(),
            composition: TextPhase::Commit,
        }),
        RenderUpdate::Input(RenderInput::Text {
            text: "に".to_owned(),
            composition: TextPhase::Preedit { cursor: Some(1) },
        }),
        RenderUpdate::Input(RenderInput::Text {
            text: "に".to_owned(),
            composition: TextPhase::Cancel,
        }),
    ] {
        let mut queue = UpdateQueue::default();
        queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
        queue.push(barrier).unwrap();
        queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
        assert_eq!(queue.len(), 3, "a barrier stops coalescing");
    }
}

#[test]
fn commands_are_barriers_to_coalescing() {
    let mut queue = UpdateQueue::default();
    queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
    queue
        .push(RenderUpdate::Command {
            name: "select".into(),
            args: JsonValue::Null,
        })
        .unwrap();
    queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
    assert_eq!(queue.len(), 3);
}

#[test]
fn adjacent_props_of_one_name_coalesce_to_the_latest_value() {
    let mut queue = UpdateQueue::default();
    let prop = |value: Option<&str>| RenderUpdate::Prop {
        name: "shading".into(),
        value: value.map(JsonValue::from),
    };
    queue.push(prop(Some("material"))).unwrap();
    queue.push(prop(Some("normals"))).unwrap();
    assert_eq!(queue.len(), 1);
    // A removal (`None`) is the latest write and wins too.
    queue.push(prop(None)).unwrap();
    assert_eq!(queue.len(), 1);
    let drained = queue.drain();
    let [RenderUpdate::Prop { name, value }] = drained.as_slice() else {
        panic!("one prop remains");
    };
    assert_eq!(&**name, "shading");
    assert_eq!(value, &None);
    // Different names are different state: no coalescing.
    queue.push(prop(Some("material"))).unwrap();
    queue
        .push(RenderUpdate::Prop {
            name: "frameRate".into(),
            value: Some(JsonValue::from(60)),
        })
        .unwrap();
    assert_eq!(queue.len(), 2);
    // A command between two same-name props is a barrier.
    queue
        .push(RenderUpdate::Command {
            name: "select".into(),
            args: JsonValue::Null,
        })
        .unwrap();
    queue.push(prop(Some("normals"))).unwrap();
    assert_eq!(queue.len(), 4);
}

#[test]
fn animated_values_coalesce_per_name() {
    let mut queue = UpdateQueue::default();
    let number = |name: &str, value: f64| RenderUpdate::AnimatedNumber {
        name: name.into(),
        value,
    };
    let color = |name: &str, value: u32| RenderUpdate::AnimatedColor {
        name: name.into(),
        value,
    };
    queue.push(number("spin", 1.0)).unwrap();
    queue.push(number("spin", 2.5)).unwrap();
    queue.push(color("tint", 0xFF0000FF)).unwrap();
    queue.push(color("tint", 0xFF00FF00)).unwrap();
    // One name across different kinds is not one state: no coalescing.
    queue.push(number("tint", 1.0)).unwrap();
    // Different names do not coalesce either.
    queue.push(number("other", 2.0)).unwrap();
    assert_eq!(queue.len(), 4);
    let drained = queue.drain();
    let [first, second, third, fourth] = drained.as_slice() else {
        panic!("four updates remain: {drained:?}");
    };
    let RenderUpdate::AnimatedNumber { name, value } = first else {
        panic!("a number: {first:?}");
    };
    assert_eq!((&**name, *value), ("spin", 2.5));
    let RenderUpdate::AnimatedColor { name, value } = second else {
        panic!("a color: {second:?}");
    };
    assert_eq!((&**name, *value), ("tint", 0xFF00FF00));
    let RenderUpdate::AnimatedNumber { name, value } = third else {
        panic!("a number: {third:?}");
    };
    assert_eq!((&**name, *value), ("tint", 1.0));
    let RenderUpdate::AnimatedNumber { name, value } = fourth else {
        panic!("a number: {fourth:?}");
    };
    assert_eq!((&**name, *value), ("other", 2.0));
}

#[test]
fn overflow_is_an_error_not_a_dropped_update() {
    let mut queue = UpdateQueue::new(1);
    queue.push(pointer(PointerPhase::Down, 0.0, 0.0)).unwrap();
    let error = queue.push(pointer(PointerPhase::Up, 1.0, 1.0)).unwrap_err();
    assert_eq!(error.code, crate::protocol::codes::QUOTA_EXCEEDED);
    assert_eq!(error.code, "ERR_NSH_QUOTA_EXCEEDED");
    assert_eq!(queue.len(), 1);
}

#[test]
fn the_prop_accessor_distinguishes_set_removed_and_absent() {
    let set = RenderUpdate::Prop {
        name: "turntable".into(),
        value: Some(JsonValue::from(true)),
    };
    assert_eq!(set.prop("turntable"), Some(Some(&JsonValue::from(true))));
    assert_eq!(set.prop("shading"), None, "a different prop name");

    let removed = RenderUpdate::Prop {
        name: "turntable".into(),
        value: None,
    };
    assert_eq!(removed.prop("turntable"), Some(None));

    let command = RenderUpdate::Command {
        name: "turntable".into(),
        args: JsonValue::Null,
    };
    assert_eq!(command.prop("turntable"), None, "a command is not a prop");
}

#[test]
fn the_command_accessor_matches_the_name_and_returns_the_args() {
    let reset = RenderUpdate::Command {
        name: "resetCamera".into(),
        args: JsonValue::from("now"),
    };
    assert_eq!(reset.command("resetCamera"), Some(&JsonValue::from("now")));
    assert_eq!(reset.command("select"), None, "a different command name");
    assert_eq!(
        pointer(PointerPhase::Down, 0.0, 0.0).command("resetCamera"),
        None
    );
}

#[test]
fn the_input_accessor_returns_only_input() {
    let update = pointer(PointerPhase::Move, 10.0, 2.0);
    let Some(RenderInput::Pointer(input)) = update.input() else {
        panic!("the update carries a pointer");
    };
    assert_eq!(input.position, [10.0, 20.0]);
    assert_eq!(input.delta, [2.0, 1.0]);

    let prop = RenderUpdate::Prop {
        name: "turntable".into(),
        value: None,
    };
    assert_eq!(prop.input(), None);
}

#[test]
fn the_animated_accessors_match_the_name_and_the_kind() {
    let number = RenderUpdate::AnimatedNumber {
        name: "spin".into(),
        value: 2.5,
    };
    assert_eq!(number.animated_number("spin"), Some(2.5));
    assert_eq!(number.animated_number("tint"), None, "a different name");
    assert_eq!(
        number.animated_color("spin"),
        None,
        "a number is not a color"
    );

    let color = RenderUpdate::AnimatedColor {
        name: "tint".into(),
        value: 0xFF0000FF,
    };
    assert_eq!(color.animated_color("tint"), Some(0xFF0000FF));
    assert_eq!(color.animated_color("spin"), None, "a different name");
    assert_eq!(
        color.animated_number("tint"),
        None,
        "a color is not a number"
    );
}
