//! The JS `pointer` command: a drag state machine over the native-component
//! protocol.
//!
//! The Windows view tree leaves mouse events to the view, so the TSX side
//! forwards one `pointer` command per event:
//! `{ phase, x, y, button, pressed, modifiers }`. The adapter turns that
//! stream into the update channel's ordered pointer phases, deltas included, so the
//! TypeScript side keeps no drag state. A right press starts its gesture on
//! the first move (the host opens the context menu instead of reporting the
//! press); a lost release ends it as a cancel.

use std::sync::atomic::{AtomicBool, Ordering};

use nsh_render_core::{
    ButtonMask, Modifiers, PointerButton, PointerDevice, PointerId, PointerInput, PointerPhase,
};
use serde_json::Value as JsonValue;

/// The `phase` values of the command.
pub mod phase {
    /// A button was pressed.
    pub const DOWN: &str = "down";
    /// The pointer moved.
    pub const MOVE: &str = "move";
    /// A button was released.
    pub const UP: &str = "up";
    /// The drag was cancelled.
    pub const CANCEL: &str = "cancel";
}

/// The `button`/`pressed` names.
pub mod button {
    /// The left button.
    pub const LEFT: &str = "left";
    /// The right button.
    pub const RIGHT: &str = "right";
    /// The middle button.
    pub const MIDDLE: &str = "middle";
}

/// The command and modifier field names.
mod field {
    pub const PHASE: &str = "phase";
    pub const X: &str = "x";
    pub const Y: &str = "y";
    pub const BUTTON: &str = "button";
    pub const PRESSED: &str = "pressed";
    pub const MODIFIERS: &str = "modifiers";
    pub const SHIFT: &str = "shift";
    pub const CONTROL: &str = "control";
    pub const ALT: &str = "alt";
    pub const PLATFORM: &str = "platform";
}

static MISSING_FIELDS_WARNED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_BUTTON_WARNED: AtomicBool = AtomicBool::new(false);
static UNKNOWN_PHASE_WARNED: AtomicBool = AtomicBool::new(false);

/// The pointer adapter of one viewport.
#[derive(Default)]
pub struct PointerAdapter {
    /// Where the pointer last was, for the view's deltas.
    at: Option<[f32; 2]>,
    /// The button the current gesture runs for, if any.
    button: Option<PointerButton>,
}

impl PointerAdapter {
    /// A fresh adapter: no position, no gesture.
    pub fn new() -> Self {
        Self::default()
    }

    /// The button of the gesture in progress.
    pub fn pressed(&self) -> Option<PointerButton> {
        self.button
    }

    /// Converts one `pointer` command into the view's pointer transitions.
    /// A malformed command or an unknown button is rejected (and warned
    /// about once) instead of becoming a wrong gesture.
    pub fn updates(&mut self, args: &JsonValue) -> Vec<PointerInput> {
        let Some(phase) = args.get(field::PHASE).and_then(JsonValue::as_str) else {
            if !MISSING_FIELDS_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring a pointer command without a phase");
            }
            return Vec::new();
        };
        let number = |name: &str| args.get(name).and_then(JsonValue::as_f64);
        let (Some(x), Some(y)) = (number(field::X), number(field::Y)) else {
            if !MISSING_FIELDS_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring a pointer command without x/y");
            }
            return Vec::new();
        };
        let position = [x as f32, y as f32];
        let button = args
            .get(field::BUTTON)
            .and_then(JsonValue::as_str)
            .and_then(pointer_button);
        let held = args
            .get(field::PRESSED)
            .and_then(JsonValue::as_str)
            .and_then(pointer_button);
        let modifiers = pointer_modifiers(args.get(field::MODIFIERS));
        let delta = self
            .at
            .map_or([0.0; 2], |at| [position[0] - at[0], position[1] - at[1]]);
        let mut updates = Vec::new();
        match phase {
            phase::DOWN => {
                if let Some(button) = button {
                    self.button = Some(button);
                    updates.push(pointer(
                        PointerPhase::Down,
                        position,
                        [0.0; 2],
                        Some(button),
                        Some(button),
                        modifiers,
                    ));
                }
            }
            // A move carries the button still held: the first one after a
            // press the host reports nothing for starts that button's
            // gesture.
            phase::MOVE => {
                if let Some(held) = held {
                    if self.button != Some(held) {
                        updates.push(pointer(
                            PointerPhase::Down,
                            position,
                            [0.0; 2],
                            Some(held),
                            Some(held),
                            modifiers,
                        ));
                        self.button = Some(held);
                    }
                    updates.push(pointer(
                        PointerPhase::Move,
                        position,
                        delta,
                        None,
                        Some(held),
                        modifiers,
                    ));
                } else if self.button.take().is_some() {
                    // The release went to a view that is not this one: the
                    // drag cannot go on.
                    updates.push(pointer(
                        PointerPhase::Cancel,
                        position,
                        [0.0; 2],
                        None,
                        None,
                        modifiers,
                    ));
                }
            }
            phase::UP => {
                if let Some(button) = button {
                    if self.button == Some(button) {
                        self.button = None;
                    }
                    updates.push(pointer(
                        PointerPhase::Up,
                        position,
                        delta,
                        Some(button),
                        None,
                        modifiers,
                    ));
                }
            }
            phase::CANCEL => {
                if self.button.take().is_some() {
                    updates.push(pointer(
                        PointerPhase::Cancel,
                        position,
                        [0.0; 2],
                        None,
                        None,
                        modifiers,
                    ));
                }
            }
            other => {
                if !UNKNOWN_PHASE_WARNED.swap(true, Ordering::Relaxed) {
                    log::warn!("ignoring a pointer command with unknown phase {other:?}");
                }
            }
        }
        self.at = Some(position);
        updates
    }
}

/// One scene pointer input: `button` is the button that changed and `held`
/// the one still down (its bit in `buttons`). The mouse reports no
/// pressure: a button down reads as 0.5, as the DOM's
/// `PointerEvent.pressure`.
fn pointer(
    phase: PointerPhase,
    position: [f32; 2],
    delta: [f32; 2],
    button: Option<PointerButton>,
    held: Option<PointerButton>,
    modifiers: Modifiers,
) -> PointerInput {
    let mut buttons = ButtonMask::NONE;
    if let Some(held) = held {
        buttons.insert(held);
    }
    PointerInput {
        phase,
        position,
        delta,
        button,
        buttons,
        modifiers,
        pointer: PointerId(0),
        device: PointerDevice::Mouse,
        pressure: if held.is_some() { 0.5 } else { 0.0 },
        tilt: [0.0, 0.0],
    }
}

/// The JS `{shift, control, alt, platform}` object as the view's
/// modifiers.
fn pointer_modifiers(modifiers: Option<&JsonValue>) -> Modifiers {
    let held = |name: &str| {
        modifiers
            .and_then(|modifiers| modifiers.get(name))
            .and_then(JsonValue::as_bool)
            .unwrap_or(false)
    };
    Modifiers {
        shift: held(field::SHIFT),
        control: held(field::CONTROL),
        alt: held(field::ALT),
        meta: held(field::PLATFORM),
    }
}

/// The JS `MouseButton` name as the view's button. An unknown name is not
/// a left button: it is rejected and warned about once.
fn pointer_button(name: &str) -> Option<PointerButton> {
    match name {
        button::LEFT => Some(PointerButton::Left),
        button::RIGHT => Some(PointerButton::Right),
        button::MIDDLE => Some(PointerButton::Middle),
        other => {
            if !UNKNOWN_BUTTON_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring an unknown pointer button {other:?}");
            }
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn updates(adapter: &mut PointerAdapter, value: JsonValue) -> Vec<PointerInput> {
        adapter.updates(&value)
    }

    #[test]
    fn a_left_drag_reports_down_move_and_up_in_order() {
        let mut adapter = PointerAdapter::new();
        let down = updates(
            &mut adapter,
            json!({ "phase": "down", "x": 10, "y": 20, "button": "left",
                    "modifiers": { "shift": true } }),
        );
        assert_eq!(down.len(), 1);
        assert_eq!(down[0].phase, PointerPhase::Down);
        assert_eq!(down[0].button, Some(PointerButton::Left));
        assert!(down[0].buttons.contains(PointerButton::Left));
        assert_eq!(down[0].pressure, 0.5);
        assert!(down[0].modifiers.shift);

        let moved = updates(
            &mut adapter,
            json!({ "phase": "move", "x": 16, "y": 24, "pressed": "left" }),
        );
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].phase, PointerPhase::Move);
        assert_eq!(moved[0].position, [16.0, 24.0]);
        assert_eq!(moved[0].delta, [6.0, 4.0]);
        assert_eq!(moved[0].buttons, {
            let mut mask = ButtonMask::NONE;
            mask.insert(PointerButton::Left);
            mask
        });

        let up = updates(
            &mut adapter,
            json!({ "phase": "up", "x": 18, "y": 26, "button": "left" }),
        );
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].phase, PointerPhase::Up);
        assert_eq!(up[0].button, Some(PointerButton::Left));
        assert!(up[0].buttons.is_empty());
        assert_eq!(adapter.pressed(), None);
    }

    #[test]
    fn a_right_press_the_host_never_reported_starts_on_its_first_move() {
        let mut adapter = PointerAdapter::new();
        let updates = updates(
            &mut adapter,
            json!({ "phase": "move", "x": 5, "y": 5, "pressed": "right" }),
        );
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].phase, PointerPhase::Down);
        assert_eq!(updates[0].button, Some(PointerButton::Right));
        assert_eq!(updates[1].phase, PointerPhase::Move);
        assert_eq!(updates[1].position, [5.0, 5.0]);
        assert_eq!(adapter.pressed(), Some(PointerButton::Right));
    }

    #[test]
    fn a_lost_release_cancels_the_drag() {
        let mut adapter = PointerAdapter::new();
        updates(
            &mut adapter,
            json!({ "phase": "down", "x": 0, "y": 0, "button": "left" }),
        );
        let cancel = updates(
            &mut adapter,
            json!({ "phase": "move", "x": 4, "y": 4, "pressed": null }),
        );
        assert_eq!(cancel.len(), 1);
        assert_eq!(cancel[0].phase, PointerPhase::Cancel);
        assert_eq!(adapter.pressed(), None);
        // With no gesture, a move is quiet.
        assert!(updates(&mut adapter, json!({ "phase": "move", "x": 5, "y": 5 })).is_empty());
    }

    #[test]
    fn an_explicit_cancel_ends_the_gesture() {
        let mut adapter = PointerAdapter::new();
        updates(
            &mut adapter,
            json!({ "phase": "down", "x": 1, "y": 2, "button": "middle" }),
        );
        let cancel = updates(&mut adapter, json!({ "phase": "cancel", "x": 3, "y": 4 }));
        assert_eq!(cancel.len(), 1);
        assert_eq!(cancel[0].phase, PointerPhase::Cancel);
        assert_eq!(adapter.pressed(), None);
        assert!(
            updates(&mut adapter, json!({ "phase": "cancel", "x": 3, "y": 4 })).is_empty(),
            "an idle adapter has nothing to cancel"
        );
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
                .updates(&json!({ "phase": "down", "x": 1, "y": 1, "button": "back" }))
                .is_empty(),
            "an unknown button is not a left button"
        );
        assert!(
            adapter
                .updates(&json!({ "phase": "teleport", "x": 1, "y": 1 }))
                .is_empty()
        );
        assert_eq!(adapter.pressed(), None);
    }

    #[test]
    fn modifiers_come_from_the_js_object() {
        let modifiers = pointer_modifiers(Some(&json!({
            "shift": true, "control": false, "alt": true, "platform": true
        })));
        assert!(modifiers.shift);
        assert!(!modifiers.control);
        assert!(modifiers.alt);
        assert!(modifiers.meta);
        assert!(pointer_modifiers(None).is_empty());
    }
}
