//! The JS `pointer` command: a pointer state machine over the
//! native-component protocol.
//!
//! The Windows view tree leaves mouse events to the view, so the TSX side
//! forwards one `pointer` command per event:
//! `{ phase, x, y, button, buttons, pointerId, device, pressure, tiltX,
//! tiltY, modifiers }`. The adapter turns that stream into the update
//! channel's ordered [`RenderInput`]s, deltas and capture transitions
//! included, so the TypeScript side keeps no drag state.
//!
//! The command's `buttons` array is authoritative when it is present: it
//! names every button held after the transition, so a chord is reported as
//! a chord and a button that went down in another view still starts its
//! gesture on the first move. The legacy single `pressed` string is still
//! accepted. A right press the host never reported starts its gesture on
//! the first move (the host opens the context menu instead of reporting the
//! press); a lost release ends the gesture as a cancel.
//!
//! The mouse reports no pressure, as the contract asks: a mouse transition
//! always carries `0.0`. A pen or touch payload passes its real
//! `pressure`, `tilt` and `pointerId` through.

use std::sync::atomic::{AtomicBool, Ordering};

use nsh_render_core::{
    ButtonMask, Modifiers, PointerButton, PointerDevice, PointerId, PointerInput, PointerPhase,
    RenderInput,
};
use serde_json::Value as JsonValue;

use crate::keymap;

/// The `phase` values of the command.
pub mod phase {
    /// A button was pressed.
    pub const DOWN: &str = "down";
    /// The pointer moved, with or without a button held.
    pub const MOVE: &str = "move";
    /// A button was released.
    pub const UP: &str = "up";
    /// The pointer entered the view.
    pub const ENTER: &str = "enter";
    /// The pointer left the view.
    pub const LEAVE: &str = "leave";
    /// The drag was cancelled.
    pub const CANCEL: &str = "cancel";
}

/// The `button`/`buttons` names.
pub mod button {
    /// The left button.
    pub const LEFT: &str = "left";
    /// The right button.
    pub const RIGHT: &str = "right";
    /// The middle button.
    pub const MIDDLE: &str = "middle";
    /// The first extra button.
    pub const BACK: &str = "back";
    /// The second extra button.
    pub const FORWARD: &str = "forward";
}

/// The command field names.
mod field {
    pub const PHASE: &str = "phase";
    pub const X: &str = "x";
    pub const Y: &str = "y";
    pub const BUTTON: &str = "button";
    pub const BUTTONS: &str = "buttons";
    pub const PRESSED: &str = "pressed";
    pub const POINTER_ID: &str = "pointerId";
    pub const DEVICE: &str = "device";
    pub const PRESSURE: &str = "pressure";
    pub const TILT_X: &str = "tiltX";
    pub const TILT_Y: &str = "tiltY";
    pub const MODIFIERS: &str = "modifiers";
}

static MISSING_FIELDS_WARNED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_BUTTON_WARNED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_PHASE_WARNED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_DEVICE_WARNED: AtomicBool = AtomicBool::new(false);

/// One pointer's last position and held buttons.
#[derive(Debug)]
struct PointerState {
    pointer: PointerId,
    at: Option<[f32; 2]>,
    /// The buttons held, in press order, which is the mask's order too.
    buttons: Vec<PointerButton>,
    device: PointerDevice,
}

impl PointerState {
    fn new(pointer: PointerId, device: PointerDevice) -> Self {
        Self {
            pointer,
            at: None,
            buttons: Vec::new(),
            device,
        }
    }

    fn mask(&self) -> ButtonMask {
        mask(&self.buttons)
    }
}

/// The pointer adapter of one viewport.
#[derive(Default)]
pub struct PointerAdapter {
    /// Every pointer the view has seen, so a multi-touch stream never lets
    /// one contact's position or buttons leak into another's.
    pointers: Vec<PointerState>,
    /// Whether a button of this view holds the pointer.
    captured: bool,
}

impl PointerAdapter {
    /// A fresh adapter: no position, no gesture.
    pub fn new() -> Self {
        Self::default()
    }

    /// The first button held, in press order, for a host that wants the
    /// gesture's primary button.
    pub fn pressed(&self) -> Option<PointerButton> {
        self.pointers
            .iter()
            .flat_map(|state| state.buttons.iter().copied())
            .next()
    }

    /// Whether a button holds the pointer.
    pub fn is_captured(&self) -> bool {
        self.captured
    }

    /// Converts one `pointer` command into the view's input.
    /// A malformed command, an unknown button or an unknown phase is
    /// rejected (and warned about once) instead of becoming a wrong
    /// gesture.
    pub fn updates(&mut self, args: &JsonValue) -> Vec<RenderInput> {
        let Some(phase) = args.get(field::PHASE).and_then(JsonValue::as_str) else {
            warn_once(
                &MISSING_FIELDS_WARNED,
                "ignoring a pointer command without a phase",
            );
            return Vec::new();
        };
        let number = |name: &str| args.get(name).and_then(JsonValue::as_f64);
        let (Some(x), Some(y)) = (number(field::X), number(field::Y)) else {
            warn_once(
                &MISSING_FIELDS_WARNED,
                "ignoring a pointer command without x/y",
            );
            return Vec::new();
        };
        let position = [x as f32, y as f32];
        let pointer = PointerId(
            args.get(field::POINTER_ID)
                .and_then(JsonValue::as_u64)
                .unwrap_or(0)
                .min(u32::MAX as u64) as u32,
        );
        let device = pointer_device(args.get(field::DEVICE));
        let modifiers = keymap::modifiers(args.get(field::MODIFIERS));
        let declared = declared_buttons(args);
        let button = args.get(field::BUTTON).and_then(button_value);
        let delta = {
            let state = self.state_mut(pointer, device);
            state
                .at
                .map_or([0.0; 2], |at| [position[0] - at[0], position[1] - at[1]])
        };
        let (pressure, tilt) = device_payload(device, args);

        let mut updates = Vec::new();
        match phase {
            phase::DOWN => {
                let button = button.or_else(|| declared.as_ref()?.first().copied());
                let Some(button) = button else {
                    return Vec::new();
                };
                let state = self.state_mut(pointer, device);
                if let Some(declared) = declared {
                    state.buttons = declared;
                }
                if !state.buttons.contains(&button) {
                    state.buttons.push(button);
                }
                updates.push(RenderInput::Pointer(pointer_input(
                    state,
                    PointerPhase::Down,
                    position,
                    [0.0; 2],
                    Some(button),
                    modifiers,
                    pressure,
                    tilt,
                )));
                let any_held = self.any_held();
                self.capture(any_held, &mut updates);
            }
            phase::MOVE => {
                let state = self.state_mut(pointer, device);
                if let Some(declared) = declared {
                    // A button first seen on a move (a host that never
                    // reported its press) starts its gesture now.
                    for &button in &declared {
                        if !state.buttons.contains(&button) {
                            state.buttons.push(button);
                            updates.push(RenderInput::Pointer(pointer_input(
                                state,
                                PointerPhase::Down,
                                position,
                                [0.0; 2],
                                Some(button),
                                modifiers,
                                pressure,
                                tilt,
                            )));
                        }
                    }
                    // A button absent from the observed set came up even
                    // if its release event went elsewhere. The synthetic
                    // `Up` carries no delta: the `Move` below is the one
                    // transition that reports the movement, so a consumer
                    // never counts it twice.
                    let released: Vec<PointerButton> = state
                        .buttons
                        .iter()
                        .copied()
                        .filter(|button| !declared.contains(button))
                        .collect();
                    for button in released {
                        state.buttons.retain(|held| *held != button);
                        updates.push(RenderInput::Pointer(pointer_input(
                            state,
                            PointerPhase::Up,
                            position,
                            [0.0; 2],
                            Some(button),
                            modifiers,
                            pressure,
                            tilt,
                        )));
                    }
                    updates.push(RenderInput::Pointer(pointer_input(
                        state,
                        PointerPhase::Move,
                        position,
                        delta,
                        None,
                        modifiers,
                        pressure,
                        tilt,
                    )));
                } else if state.buttons.is_empty() {
                    // A hover move: no button held, still a transition.
                    updates.push(RenderInput::Pointer(pointer_input(
                        state,
                        PointerPhase::Move,
                        position,
                        delta,
                        None,
                        modifiers,
                        pressure,
                        tilt,
                    )));
                } else {
                    // A move that names no held buttons after a press the
                    // adapter accepted: the release went to a view that is
                    // not this one, so the drag cannot go on.
                    state.buttons.clear();
                    updates.push(RenderInput::Pointer(pointer_input(
                        state,
                        PointerPhase::Cancel,
                        position,
                        [0.0; 2],
                        None,
                        modifiers,
                        pressure,
                        tilt,
                    )));
                }
                // Whether any pointer still holds a button decides the
                // capture: releasing one contact of a multi-touch gesture
                // must not drop it while another contact is still down.
                let any_held = self.any_held();
                self.capture(any_held, &mut updates);
            }
            phase::UP => {
                let (released, remove) = {
                    let state = self.state_mut(pointer, device);
                    let button =
                        button.or_else(|| (state.buttons.len() == 1).then(|| state.buttons[0]));
                    match button {
                        Some(button) => {
                            if let Some(declared) = declared {
                                state.buttons = declared;
                            }
                            state.buttons.retain(|held| *held != button);
                            updates.push(RenderInput::Pointer(pointer_input(
                                state,
                                PointerPhase::Up,
                                position,
                                delta,
                                Some(button),
                                modifiers,
                                pressure,
                                tilt,
                            )));
                            (true, pointer != PointerId(0) && state.buttons.is_empty())
                        }
                        // Nothing to release: a non-mouse contact that never
                        // held a button still gives up its slot.
                        None => (false, pointer != PointerId(0) && state.buttons.is_empty()),
                    }
                };
                if released {
                    let any_held = self.any_held();
                    self.capture(any_held, &mut updates);
                }
                self.remove_if(pointer, remove);
            }
            phase::ENTER | phase::LEAVE => {
                let state = self.state_mut(pointer, device);
                if let Some(declared) = declared {
                    // The host observed the button set: reconcile the
                    // transitions that happened outside this view, so a
                    // gesture neither starts nor ends silently.
                    for &button in &declared {
                        if !state.buttons.contains(&button) {
                            state.buttons.push(button);
                            updates.push(RenderInput::Pointer(pointer_input(
                                state,
                                PointerPhase::Down,
                                position,
                                [0.0; 2],
                                Some(button),
                                modifiers,
                                pressure,
                                tilt,
                            )));
                        }
                    }
                    let released: Vec<PointerButton> = state
                        .buttons
                        .iter()
                        .copied()
                        .filter(|button| !declared.contains(button))
                        .collect();
                    for button in released {
                        state.buttons.retain(|held| *held != button);
                        updates.push(RenderInput::Pointer(pointer_input(
                            state,
                            PointerPhase::Up,
                            position,
                            [0.0; 2],
                            Some(button),
                            modifiers,
                            pressure,
                            tilt,
                        )));
                    }
                }
                let phase = if phase == phase::ENTER {
                    PointerPhase::Enter
                } else {
                    PointerPhase::Leave
                };
                updates.push(RenderInput::Pointer(pointer_input(
                    state, phase, position, delta, None, modifiers, pressure, tilt,
                )));
                let any_held = self.any_held();
                self.capture(any_held, &mut updates);
            }
            phase::CANCEL => {
                let (cancelled, remove) = {
                    let state = self.state_mut(pointer, device);
                    if state.buttons.is_empty() {
                        (false, pointer != PointerId(0))
                    } else {
                        state.buttons.clear();
                        updates.push(RenderInput::Pointer(pointer_input(
                            state,
                            PointerPhase::Cancel,
                            position,
                            [0.0; 2],
                            None,
                            modifiers,
                            pressure,
                            tilt,
                        )));
                        (true, pointer != PointerId(0))
                    }
                };
                if cancelled {
                    let any_held = self.any_held();
                    self.capture(any_held, &mut updates);
                }
                self.remove_if(pointer, remove);
            }
            other => {
                warn_once(
                    &UNKNOWN_PHASE_WARNED,
                    &format!("ignoring a pointer command with unknown phase {other:?}"),
                );
            }
        }
        // A pointer removed by an ending transition must not be recreated
        // just to remember its last position.
        if let Some(state) = self
            .pointers
            .iter_mut()
            .find(|state| state.pointer == pointer)
        {
            state.at = Some(position);
            state.device = device;
        }
        updates
    }

    /// Whether any pointer of this view holds a button.
    fn any_held(&self) -> bool {
        self.pointers.iter().any(|state| !state.buttons.is_empty())
    }

    /// Drops a non-mouse pointer's slot once its gesture has ended.
    fn remove_if(&mut self, pointer: PointerId, remove: bool) {
        if remove {
            self.pointers.retain(|state| state.pointer != pointer);
        }
    }

    fn state_mut(&mut self, pointer: PointerId, device: PointerDevice) -> &mut PointerState {
        if let Some(index) = self
            .pointers
            .iter()
            .position(|state| state.pointer == pointer)
        {
            self.pointers[index].device = device;
            return &mut self.pointers[index];
        }
        self.pointers.push(PointerState::new(pointer, device));
        self.pointers.last_mut().expect("just pushed")
    }

    /// Emits the capture transition the contract promises, only when the
    /// state really changed.
    fn capture(&mut self, captured: bool, updates: &mut Vec<RenderInput>) {
        if self.captured == captured {
            return;
        }
        self.captured = captured;
        updates.push(RenderInput::Capture { captured });
    }
}

fn mask(buttons: &[PointerButton]) -> ButtonMask {
    let mut mask = ButtonMask::NONE;
    for &button in buttons {
        mask.insert(button);
    }
    mask
}

/// One pointer transition, with the state after the transition.
#[allow(clippy::too_many_arguments)]
fn pointer_input(
    state: &PointerState,
    phase: PointerPhase,
    position: [f32; 2],
    delta: [f32; 2],
    button: Option<PointerButton>,
    modifiers: Modifiers,
    pressure: f32,
    tilt: [f32; 2],
) -> PointerInput {
    PointerInput {
        phase,
        position,
        delta,
        button,
        buttons: state.mask(),
        modifiers,
        pointer: state.pointer,
        device: state.device,
        pressure,
        tilt,
    }
}

/// The buttons the command observes as held, when it says so.
///
/// `buttons` is authoritative, including an explicit `null`/empty list. The
/// legacy `pressed` string names one held button; a `null` or absent
/// `pressed` says nothing about the set, which keeps the old "lost release"
/// cancel rule working.
fn declared_buttons(args: &JsonValue) -> Option<Vec<PointerButton>> {
    if let Some(value) = args.get(field::BUTTONS) {
        if value.is_null() {
            return Some(Vec::new());
        }
        let array = value.as_array()?;
        let mut buttons = Vec::new();
        for value in array {
            if let Some(button) = button_value(value)
                && !buttons.contains(&button)
            {
                buttons.push(button);
            }
        }
        return Some(buttons);
    }
    let value = args.get(field::PRESSED)?;
    if value.is_null() {
        return None;
    }
    button_value(value).map(|button| vec![button])
}

/// The JS button name or DOM button number as the view's button.
fn button_value(value: &JsonValue) -> Option<PointerButton> {
    if let Some(name) = value.as_str() {
        return match name {
            button::LEFT => Some(PointerButton::Left),
            button::RIGHT => Some(PointerButton::Right),
            button::MIDDLE => Some(PointerButton::Middle),
            button::BACK => Some(PointerButton::Other(3)),
            button::FORWARD => Some(PointerButton::Other(4)),
            other => {
                warn_unknown_button(other);
                None
            }
        };
    }
    match value.as_u64()? {
        0 => Some(PointerButton::Left),
        1 => Some(PointerButton::Middle),
        2 => Some(PointerButton::Right),
        number if number <= u16::MAX as u64 => Some(PointerButton::Other(number as u16)),
        _ => None,
    }
}

fn pointer_device(value: Option<&JsonValue>) -> PointerDevice {
    match value.and_then(JsonValue::as_str).unwrap_or("mouse") {
        "mouse" => PointerDevice::Mouse,
        "pen" | "stylus" => PointerDevice::Pen,
        "touch" => PointerDevice::Touch,
        other => {
            warn_once(
                &UNKNOWN_DEVICE_WARNED,
                &format!("ignoring an unknown pointer device {other:?}; using the mouse"),
            );
            PointerDevice::Mouse
        }
    }
}

/// The pressure and tilt a transition carries. The mouse reports neither,
/// even when the platform's own event claims a Force Touch pressure.
fn device_payload(device: PointerDevice, args: &JsonValue) -> (f32, [f32; 2]) {
    if device == PointerDevice::Mouse {
        return (0.0, [0.0, 0.0]);
    }
    let number = |name: &str| args.get(name).and_then(JsonValue::as_f64);
    let pressure = number(field::PRESSURE).unwrap_or(0.0).clamp(0.0, 1.0) as f32;
    let tilt = [
        number(field::TILT_X).unwrap_or(0.0).clamp(-1.0, 1.0) as f32,
        number(field::TILT_Y).unwrap_or(0.0).clamp(-1.0, 1.0) as f32,
    ];
    // A pen carries pressure and tilt; a touch may carry pressure only.
    match device {
        PointerDevice::Pen => (pressure, tilt),
        _ => (pressure, [0.0, 0.0]),
    }
}

fn warn_unknown_button(button: &str) {
    warn_once(
        &UNKNOWN_BUTTON_WARNED,
        &format!("ignoring an unknown pointer button {button:?}"),
    );
}

fn warn_once(flag: &AtomicBool, message: &str) {
    if !flag.swap(true, Ordering::Relaxed) {
        log::warn!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn inputs(adapter: &mut PointerAdapter, value: JsonValue) -> Vec<RenderInput> {
        adapter.updates(&value)
    }

    fn pointers(updates: &[RenderInput]) -> Vec<PointerInput> {
        updates
            .iter()
            .filter_map(|update| match update {
                RenderInput::Pointer(pointer) => Some(*pointer),
                _ => None,
            })
            .collect()
    }

    fn captures(updates: &[RenderInput]) -> Vec<bool> {
        updates
            .iter()
            .filter_map(|update| match update {
                RenderInput::Capture { captured } => Some(*captured),
                _ => None,
            })
            .collect()
    }

    fn left() -> ButtonMask {
        let mut mask = ButtonMask::NONE;
        mask.insert(PointerButton::Left);
        mask
    }

    #[test]
    fn a_left_drag_reports_down_move_and_up_with_its_capture() {
        let mut adapter = PointerAdapter::new();
        let down = inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 10, "y": 20, "button": "left",
                    "modifiers": { "shift": true } }),
        );
        let pointer = pointers(&down);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Down);
        assert_eq!(pointer[0].button, Some(PointerButton::Left));
        assert_eq!(pointer[0].buttons, left());
        assert_eq!(pointer[0].pressure, 0.0, "the mouse never reports pressure");
        assert!(pointer[0].modifiers.shift);
        assert_eq!(captures(&down), [true]);
        assert!(adapter.is_captured());

        let moved = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 16, "y": 24, "buttons": ["left"],
                    "pointerId": 0 }),
        );
        let pointer = pointers(&moved);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Move);
        assert_eq!(pointer[0].position, [16.0, 24.0]);
        assert_eq!(pointer[0].delta, [6.0, 4.0]);
        assert_eq!(pointer[0].buttons, left());
        assert!(captures(&moved).is_empty());

        let up = inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 18, "y": 26, "button": "left",
                    "buttons": [] }),
        );
        let pointer = pointers(&up);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Up);
        assert_eq!(pointer[0].button, Some(PointerButton::Left));
        assert!(pointer[0].buttons.is_empty());
        assert_eq!(captures(&up), [false]);
        assert_eq!(adapter.pressed(), None);
        assert!(!adapter.is_captured());
    }

    #[test]
    fn a_hover_move_enter_and_leave_are_reported_without_buttons() {
        let mut adapter = PointerAdapter::new();
        let enter = inputs(&mut adapter, json!({ "phase": "enter", "x": 1, "y": 2 }));
        let pointer = pointers(&enter);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Enter);
        assert!(pointer[0].buttons.is_empty());

        let moved = inputs(&mut adapter, json!({ "phase": "move", "x": 5, "y": 6 }));
        let pointer = pointers(&moved);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Move);
        assert_eq!(pointer[0].delta, [4.0, 4.0]);
        assert!(pointer[0].buttons.is_empty());
        assert!(captures(&moved).is_empty());

        let leave = inputs(&mut adapter, json!({ "phase": "leave", "x": 7, "y": 8 }));
        let pointer = pointers(&leave);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Leave);
    }

    #[test]
    fn releasing_one_contact_keeps_the_capture_of_another() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 0, "y": 0, "button": "left",
                    "pointerId": 0, "buttons": ["left"] }),
        );
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 10, "y": 10, "button": "left",
                    "pointerId": 1, "device": "touch", "buttons": ["left"] }),
        );
        assert!(adapter.is_captured());

        // The second contact lifts; the first still holds its button, so the
        // capture must not be released.
        let up = inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 10, "y": 10, "button": "left",
                    "pointerId": 1, "device": "touch", "buttons": [] }),
        );
        assert_eq!(pointers(&up).len(), 1);
        assert!(
            captures(&up).is_empty(),
            "another contact still holds the capture"
        );
        assert!(adapter.is_captured());
        assert_eq!(adapter.pressed(), Some(PointerButton::Left));

        // The last held contact releases it.
        let last = inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 0, "y": 0, "button": "left",
                    "pointerId": 0, "buttons": [] }),
        );
        assert_eq!(captures(&last), [false]);
        assert!(!adapter.is_captured());
    }

    #[test]
    fn enter_and_leave_reconcile_the_buttons_they_observe() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 1, "y": 1, "button": "left" }),
        );

        // Leaving with no button reported means the release happened outside
        // this view: a synthetic `Up` ends the gesture before the `Leave`.
        let leave = inputs(
            &mut adapter,
            json!({ "phase": "leave", "x": 2, "y": 2, "buttons": [] }),
        );
        let pointer = pointers(&leave);
        assert_eq!(pointer.len(), 2);
        assert_eq!(pointer[0].phase, PointerPhase::Up);
        assert_eq!(pointer[0].button, Some(PointerButton::Left));
        assert_eq!(pointer[0].delta, [0.0, 0.0], "a synthetic Up has no delta");
        assert_eq!(pointer[1].phase, PointerPhase::Leave);
        assert_eq!(captures(&leave), [false]);

        // Entering with a held button starts its gesture.
        let enter = inputs(
            &mut adapter,
            json!({ "phase": "enter", "x": 3, "y": 3, "buttons": ["right"] }),
        );
        let pointer = pointers(&enter);
        assert_eq!(pointer.len(), 2);
        assert_eq!(pointer[0].phase, PointerPhase::Down);
        assert_eq!(pointer[0].button, Some(PointerButton::Right));
        assert_eq!(pointer[1].phase, PointerPhase::Enter);
        assert_eq!(captures(&enter), [true]);
        assert!(adapter.is_captured());
    }

    #[test]
    fn a_finished_touch_contact_keeps_no_pointer_state() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 1, "y": 1, "button": "left",
                    "pointerId": 4, "device": "touch" }),
        );
        assert_eq!(adapter.pointers.len(), 1);

        inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 1, "y": 1, "button": "left",
                    "pointerId": 4, "device": "touch", "buttons": [] }),
        );
        assert!(
            adapter.pointers.is_empty(),
            "an ended non-mouse contact releases its slot"
        );

        // The mouse (id 0) is the hovering pointer and is kept.
        inputs(&mut adapter, json!({ "phase": "move", "x": 1, "y": 1 }));
        inputs(&mut adapter, json!({ "phase": "leave", "x": 1, "y": 1 }));
        assert_eq!(adapter.pointers.len(), 1);
    }

    #[test]
    fn a_synthetic_release_does_not_repeat_the_move_delta() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 0, "y": 0, "button": "left" }),
        );

        let moved = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 5, "y": 5, "buttons": [] }),
        );
        let pointer = pointers(&moved);
        assert_eq!(pointer.len(), 2);
        assert_eq!(pointer[0].phase, PointerPhase::Up);
        assert_eq!(
            pointer[0].delta,
            [0.0, 0.0],
            "the synthetic Up carries no movement"
        );
        assert_eq!(pointer[1].phase, PointerPhase::Move);
        assert_eq!(pointer[1].delta, [5.0, 5.0], "the Move is the only delta");
    }

    #[test]
    fn a_multi_button_chord_keeps_every_button_in_the_mask() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 0, "y": 0, "button": "left",
                    "buttons": ["left"] }),
        );
        let second = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 1, "y": 1,
                    "buttons": ["left", "right"] }),
        );
        let pointer = pointers(&second);
        let down = pointer
            .iter()
            .find(|pointer| pointer.phase == PointerPhase::Down)
            .expect("the right button started on the move");
        assert_eq!(down.button, Some(PointerButton::Right));
        assert!(down.buttons.contains(PointerButton::Left));
        assert!(down.buttons.contains(PointerButton::Right));
        let moved = pointer.last().expect("the move follows the down");
        assert_eq!(moved.phase, PointerPhase::Move);
        assert!(moved.buttons.contains(PointerButton::Left));
        assert!(moved.buttons.contains(PointerButton::Right));

        // Releasing the left button leaves the right one held.
        let released = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 2, "y": 2, "buttons": ["right"] }),
        );
        let pointer = pointers(&released);
        let up = pointer
            .iter()
            .find(|pointer| pointer.phase == PointerPhase::Up)
            .expect("the left button came up");
        assert_eq!(up.button, Some(PointerButton::Left));
        assert!(!up.buttons.contains(PointerButton::Left));
        assert!(up.buttons.contains(PointerButton::Right));
        assert!(captures(&released).is_empty(), "one button still holds it");

        let up = inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 3, "y": 3, "button": "right",
                    "buttons": [] }),
        );
        assert_eq!(captures(&up), [false]);
        assert_eq!(adapter.pressed(), None);
    }

    #[test]
    fn one_missing_press_starts_on_the_first_move_and_one_lost_release_cancels() {
        let mut adapter = PointerAdapter::new();
        let started = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 5, "y": 5, "pressed": "right" }),
        );
        let pointer = pointers(&started);
        assert_eq!(pointer.len(), 2);
        assert_eq!(pointer[0].phase, PointerPhase::Down);
        assert_eq!(pointer[0].button, Some(PointerButton::Right));
        assert_eq!(pointer[1].phase, PointerPhase::Move);
        assert_eq!(pointer[1].position, [5.0, 5.0]);
        assert_eq!(adapter.pressed(), Some(PointerButton::Right));

        let cancel = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 6, "y": 6, "pressed": null }),
        );
        let pointer = pointers(&cancel);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Cancel);
        assert_eq!(captures(&cancel), [false]);
        assert_eq!(adapter.pressed(), None);
    }

    #[test]
    fn an_explicit_cancel_ends_the_gesture_and_releases_the_capture() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 1, "y": 2, "button": "middle" }),
        );
        let cancel = inputs(&mut adapter, json!({ "phase": "cancel", "x": 3, "y": 4 }));
        let pointer = pointers(&cancel);
        assert_eq!(pointer.len(), 1);
        assert_eq!(pointer[0].phase, PointerPhase::Cancel);
        assert_eq!(captures(&cancel), [false]);
        assert_eq!(adapter.pressed(), None);
        assert!(
            inputs(&mut adapter, json!({ "phase": "cancel", "x": 3, "y": 4 })).is_empty(),
            "an idle adapter has nothing to cancel"
        );
    }

    #[test]
    fn a_pen_passes_pressure_tilt_and_pointer_id_through() {
        let mut adapter = PointerAdapter::new();
        let down = inputs(
            &mut adapter,
            json!({
                "phase": "down",
                "x": 4,
                "y": 5,
                "button": "left",
                "pointerId": 7,
                "device": "pen",
                "pressure": 0.65,
                "tiltX": 0.3,
                "tiltY": -0.4
            }),
        );
        let pointer = pointers(&down);
        assert_eq!(pointer[0].device, PointerDevice::Pen);
        assert_eq!(pointer[0].pointer, PointerId(7));
        assert_eq!(pointer[0].pressure, 0.65);
        assert_eq!(pointer[0].tilt, [0.3, -0.4]);
        // Out-of-range values are clamped, never passed through raw.
        let moved = inputs(
            &mut adapter,
            json!({
                "phase": "move",
                "x": 5,
                "y": 6,
                "buttons": ["left"],
                "pointerId": 7,
                "device": "pen",
                "pressure": 3.0
            }),
        );
        let pointer = pointers(&moved);
        assert_eq!(pointer[0].pressure, 1.0);
    }

    #[test]
    fn a_mouse_never_reports_pressure_even_when_the_payload_does() {
        let mut adapter = PointerAdapter::new();
        let down = inputs(
            &mut adapter,
            json!({
                "phase": "down", "x": 1, "y": 2, "button": "left",
                "device": "mouse", "pressure": 0.5
            }),
        );
        assert_eq!(pointers(&down)[0].pressure, 0.0);
    }

    #[test]
    fn a_touch_keeps_its_own_pointer_state() {
        let mut adapter = PointerAdapter::new();
        let first = inputs(
            &mut adapter,
            json!({
                "phase": "down", "x": 1, "y": 1, "button": "left",
                "pointerId": 1, "device": "touch", "pressure": 0.4
            }),
        );
        let second = inputs(
            &mut adapter,
            json!({
                "phase": "down", "x": 9, "y": 9, "button": "left",
                "pointerId": 2, "device": "touch", "pressure": 0.6
            }),
        );
        assert_eq!(pointers(&first)[0].pointer, PointerId(1));
        assert_eq!(pointers(&first)[0].pressure, 0.4);
        assert_eq!(pointers(&second)[0].pointer, PointerId(2));
        assert_eq!(pointers(&second)[0].pressure, 0.6);

        let moved = inputs(
            &mut adapter,
            json!({
                "phase": "move", "x": 2, "y": 3, "buttons": ["left"],
                "pointerId": 1, "device": "touch"
            }),
        );
        let pointer = pointers(&moved);
        assert_eq!(pointer[0].pointer, PointerId(1));
        assert_eq!(pointer[0].position, [2.0, 3.0]);
        assert_eq!(pointer[0].delta, [1.0, 2.0]);
    }

    #[test]
    fn the_legacy_pressed_string_still_starts_and_ends_a_drag() {
        let mut adapter = PointerAdapter::new();
        inputs(
            &mut adapter,
            json!({ "phase": "down", "x": 0, "y": 0, "button": "left" }),
        );
        let moved = inputs(
            &mut adapter,
            json!({ "phase": "move", "x": 4, "y": 4, "pressed": "left" }),
        );
        assert_eq!(pointers(&moved)[0].phase, PointerPhase::Move);
        assert_eq!(pointers(&moved)[0].buttons, left());
        let up = inputs(
            &mut adapter,
            json!({ "phase": "up", "x": 4, "y": 4, "button": "left" }),
        );
        assert_eq!(pointers(&up)[0].phase, PointerPhase::Up);
        assert_eq!(captures(&up), [false]);
    }

    #[test]
    fn a_malformed_or_unknown_command_is_rejected_not_guessed() {
        let mut adapter = PointerAdapter::new();
        assert!(adapter.updates(&json!({ "x": 1, "y": 1 })).is_empty());
        assert!(
            adapter
                .updates(&json!({ "phase": "down", "x": 1 }))
                .is_empty()
        );
        assert!(
            adapter
                .updates(&json!({ "phase": "down", "x": 1, "y": 1, "button": "banana" }))
                .is_empty(),
            "an unknown button is not a left button"
        );
        assert!(
            adapter
                .updates(&json!({ "phase": "teleport", "x": 1, "y": 1 }))
                .is_empty()
        );
        assert_eq!(adapter.pressed(), None);
        assert!(!adapter.is_captured());
    }

    #[test]
    fn button_names_and_dom_numbers_agree() {
        assert_eq!(button_value(&json!("left")), Some(PointerButton::Left));
        assert_eq!(button_value(&json!("middle")), Some(PointerButton::Middle));
        assert_eq!(button_value(&json!("right")), Some(PointerButton::Right));
        assert_eq!(button_value(&json!("back")), Some(PointerButton::Other(3)));
        assert_eq!(
            button_value(&json!("forward")),
            Some(PointerButton::Other(4))
        );
        assert_eq!(button_value(&json!(0)), Some(PointerButton::Left));
        assert_eq!(button_value(&json!(1)), Some(PointerButton::Middle));
        assert_eq!(button_value(&json!(2)), Some(PointerButton::Right));
        assert_eq!(button_value(&json!(5)), Some(PointerButton::Other(5)));
        assert_eq!(button_value(&json!("banana")), None);
    }
}
