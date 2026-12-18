//! GTK input events mapped to the contract's device-neutral input.
//!
//! Pointer, scroll, key and focus input arrive through GTK 4 event
//! controllers attached to the render widget — the NshView's capture-phase
//! handler lets press, motion and touch events through to a hosted native
//! widget. Positions are widget-relative logical points.

use std::cell::RefCell;
use std::rc::Rc;

use nsh_platform_linux::gtk4::{
    self as gtk, gdk,
    glib::{self, translate::IntoGlib},
    prelude::*,
};
use nsh_render_component::keymap;
use nsh_render_core::{
    ButtonMask, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId, PointerInput,
    PointerPhase, RenderInput, RenderUpdate, TextPhase, UpdateSink,
};

use crate::widget::RenderWidget;

/// The wired controllers plus the input-method context the host can reset
/// when the viewport is hidden or loses focus.
pub(crate) struct InputHandle {
    state: Rc<RefCell<InputState>>,
    im: gtk::IMContext,
}

impl InputHandle {
    /// Cancels held pointer buttons and any active input-method composition.
    pub(crate) fn cancel_all(&self) {
        // Reset the IM context first, outside the state borrow: its
        // preedit-changed signal runs synchronously and reports the
        // cancelled composition itself.
        self.im.reset();
        let mut state = self.state.borrow_mut();
        state.cancel_composition();
        state.cancel_all();
    }
}

/// One viewport's pointer state and the update channel input is sent to.
pub(crate) struct InputState {
    updates: Option<UpdateSink>,
    last_position: Option<[f32; 2]>,
    held_buttons: Vec<PointerButton>,
    /// The current input-method composition's preedit text, if any.
    marked: Option<String>,
}

impl InputState {
    fn send(&self, input: RenderInput) {
        if let Some(updates) = &self.updates {
            updates(RenderUpdate::Input(input));
        }
    }

    fn buttons(&self) -> ButtonMask {
        let mut mask = ButtonMask::NONE;
        for button in &self.held_buttons {
            mask.insert(*button);
        }
        mask
    }

    fn pointer_with_modifiers(
        &mut self,
        phase: PointerPhase,
        button: Option<PointerButton>,
        position: [f32; 2],
        modifiers: Modifiers,
    ) {
        let delta = self.last_position.map_or([0.0; 2], |previous| {
            [position[0] - previous[0], position[1] - previous[1]]
        });
        self.last_position = Some(position);
        let input = PointerInput {
            phase,
            position,
            delta,
            button,
            buttons: self.buttons(),
            modifiers,
            pointer: PointerId(0),
            device: PointerDevice::Mouse,
            pressure: 0.0,
            tilt: [0.0; 2],
        };
        self.send(RenderInput::Pointer(input));
    }

    /// Cancels every held button and releases the pointer capture: used
    /// when the widget is hidden, leaves the window, or loses focus.
    pub(crate) fn cancel_all(&mut self) {
        let held = std::mem::take(&mut self.held_buttons);
        if held.is_empty() {
            return;
        }
        for button in held {
            let mut input = PointerInput::new(PointerPhase::Cancel, [0.0, 0.0]);
            input.button = Some(button);
            self.send(RenderInput::Pointer(input));
        }
        self.send(RenderInput::Capture { captured: false });
    }

    /// Drops the last pointer position (pointer left the widget).
    fn pointer_left(&mut self) {
        if let Some(position) = self.last_position.take() {
            let input = PointerInput::new(PointerPhase::Leave, position);
            self.send(RenderInput::Pointer(input));
        }
    }

    /// Forwards an input method's committed text.
    fn commit_text(&mut self, text: &str) {
        self.marked = None;
        self.send(RenderInput::Text {
            text: text.to_owned(),
            composition: TextPhase::Commit,
        });
    }

    /// Forwards a composition update: non-empty text is the current preedit;
    /// an empty preedit ends (cancels) a previous composition.
    fn preedit_changed(&mut self, text: &str, cursor: Option<usize>) {
        if text.is_empty() {
            self.cancel_composition();
            return;
        }
        self.marked = Some(text.to_owned());
        self.send(RenderInput::Text {
            text: text.to_owned(),
            composition: TextPhase::Preedit { cursor },
        });
    }

    /// Reports an abandoned composition once, if one was active.
    fn cancel_composition(&mut self) {
        if let Some(previous) = self.marked.take() {
            self.send(RenderInput::Text {
                text: previous,
                composition: TextPhase::Cancel,
            });
        }
    }
}

/// Attaches the controllers to `widget` and returns the input handle so the
/// host can cancel held buttons and compositions on visibility or focus loss.
pub(crate) fn attach(widget: &RenderWidget, updates: Option<UpdateSink>) -> InputHandle {
    let state = Rc::new(RefCell::new(InputState {
        updates,
        last_position: None,
        held_buttons: Vec::new(),
        marked: None,
    }));

    // Pointer buttons.
    let click = gtk::GestureClick::new();
    click.set_button(0);
    click.connect_pressed({
        let state = state.clone();
        let widget = widget.downgrade();
        move |gesture, _n_press, x, y| {
            let position = [x as f32, y as f32];
            let button = pointer_button(gesture.current_button());
            let modifiers = modifiers_from_state(gesture.current_event_state());
            let mut input = state.borrow_mut();
            let was_empty = input.held_buttons.is_empty();
            if !input.held_buttons.contains(&button) {
                input.held_buttons.push(button);
            }
            input.pointer_with_modifiers(PointerPhase::Down, Some(button), position, modifiers);
            if was_empty {
                input.send(RenderInput::Capture { captured: true });
            }
            drop(input);
            if let Some(widget) = widget.upgrade() {
                let _ = widget.grab_focus();
            }
        }
    });
    click.connect_released({
        let state = state.clone();
        move |gesture, _n_press, x, y| {
            let position = [x as f32, y as f32];
            let button = pointer_button(gesture.current_button());
            let modifiers = modifiers_from_state(gesture.current_event_state());
            let mut input = state.borrow_mut();
            input.held_buttons.retain(|held| *held != button);
            input.pointer_with_modifiers(PointerPhase::Up, Some(button), position, modifiers);
            if input.held_buttons.is_empty() {
                input.send(RenderInput::Capture { captured: false });
            }
        }
    });
    click.connect_cancel({
        let state = state.clone();
        move |_gesture, _sequence| {
            state.borrow_mut().cancel_all();
        }
    });
    widget.add_controller(click);

    // Hover and movement.
    let motion = gtk::EventControllerMotion::new();
    motion.connect_enter({
        let state = state.clone();
        move |controller, x, y| {
            let mut input = state.borrow_mut();
            input.pointer_with_modifiers(
                PointerPhase::Enter,
                None,
                [x as f32, y as f32],
                modifiers_from_state(controller.current_event_state()),
            );
        }
    });
    motion.connect_leave({
        let state = state.clone();
        move |_controller| {
            state.borrow_mut().pointer_left();
        }
    });
    motion.connect_motion({
        let state = state.clone();
        move |controller, x, y| {
            let mut input = state.borrow_mut();
            input.pointer_with_modifiers(
                PointerPhase::Move,
                None,
                [x as f32, y as f32],
                modifiers_from_state(controller.current_event_state()),
            );
        }
    });
    widget.add_controller(motion);

    // Scroll wheel / trackpad.
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    scroll.connect_scroll({
        let state = state.clone();
        move |controller, dx, dy| {
            let input = state.borrow();
            let position = input.last_position.unwrap_or([0.0, 0.0]);
            input.send(RenderInput::Scroll {
                position,
                delta: [dx as f32, dy as f32],
                precise: matches!(controller.unit(), gdk::ScrollUnit::Surface),
                modifiers: modifiers_from_state(controller.current_event_state()),
            });
            glib::Propagation::Proceed
        }
    });
    widget.add_controller(scroll);

    // Input method: GTK feeds key events to the IM context before the key
    // controller emits them, so a consumed key never reaches the Key path;
    // committed and preedit text arrive on the context's own signals.
    let im: gtk::IMContext = gtk::IMMulticontext::new().upcast();
    im.set_client_widget(Some(widget));
    im.set_use_preedit(true);
    im.connect_commit({
        let state = state.clone();
        move |_im, text| {
            state.borrow_mut().commit_text(text);
        }
    });
    im.connect_preedit_changed({
        let state = state.clone();
        move |im| {
            let (text, _attributes, cursor) = im.preedit_string();
            state
                .borrow_mut()
                .preedit_changed(&text, usize::try_from(cursor).ok());
        }
    });

    // Keyboard.
    let key = gtk::EventControllerKey::new();
    key.set_im_context(Some(&im));
    key.connect_key_pressed({
        let state = state.clone();
        move |_controller, keyval, _keycode, modifier_state| {
            let modifiers = modifiers_from_state(modifier_state);
            let input = state.borrow();
            input.send(RenderInput::Key {
                phase: KeyPhase::Down,
                key: key_from_keyval(keyval),
                modifiers,
            });
            if let Some(text) = printable_text(keyval, modifiers) {
                input.send(RenderInput::Text {
                    text,
                    composition: TextPhase::Commit,
                });
            }
            glib::Propagation::Proceed
        }
    });
    key.connect_key_released({
        let state = state.clone();
        move |_controller, keyval, _keycode, modifier_state| {
            state.borrow().send(RenderInput::Key {
                phase: KeyPhase::Up,
                key: key_from_keyval(keyval),
                modifiers: modifiers_from_state(modifier_state),
            });
        }
    });
    widget.add_controller(key);

    // Keyboard focus.
    let focus = gtk::EventControllerFocus::new();
    focus.connect_enter({
        let state = state.clone();
        let im = im.clone();
        move |_controller| {
            im.focus_in();
            state.borrow().send(RenderInput::Focus { focused: true });
        }
    });
    focus.connect_leave({
        let state = state.clone();
        let im = im.clone();
        move |_controller| {
            im.focus_out();
            im.reset();
            let mut input = state.borrow_mut();
            input.cancel_composition();
            input.cancel_all();
            input.send(RenderInput::Focus { focused: false });
        }
    });
    widget.add_controller(focus);

    InputHandle { state, im }
}

/// GDK modifiers → the portable [`Modifiers`].
pub(crate) fn modifiers_from_state(state: gdk::ModifierType) -> Modifiers {
    Modifiers {
        shift: state.contains(gdk::ModifierType::SHIFT_MASK),
        control: state.contains(gdk::ModifierType::CONTROL_MASK),
        alt: state.contains(gdk::ModifierType::ALT_MASK),
        meta: state.contains(gdk::ModifierType::META_MASK)
            || state.contains(gdk::ModifierType::SUPER_MASK),
    }
}

/// GDK button number → [`PointerButton`].
pub(crate) fn pointer_button(button: u32) -> PointerButton {
    match button {
        1 => PointerButton::Left,
        2 => PointerButton::Middle,
        3 => PointerButton::Right,
        other => PointerButton::Other(other.min(u16::MAX as u32) as u16),
    }
}

/// The text a plain key press commits, or `None` for control shortcuts and
/// non-printing keys. Shift is allowed; Control, Alt and Meta are chords.
fn printable_text(keyval: gdk::Key, modifiers: Modifiers) -> Option<String> {
    if modifiers.control || modifiers.alt || modifiers.meta {
        return None;
    }
    let character = keyval.to_unicode()?;
    if character.is_control() {
        return None;
    }
    Some(character.to_string())
}

/// A GDK keyval → the portable [`Key`], or [`Key::Other`] with the raw
/// keyval for a key outside the portable keymap.
pub(crate) fn key_from_keyval(keyval: gdk::Key) -> Key {
    if let Some(character) = keyval.to_unicode()
        && (character.is_ascii_alphabetic() || character.is_ascii_digit())
    {
        let name = character.to_ascii_lowercase().to_string();
        if let Some(key) = keymap::key(&name) {
            return key;
        }
    }
    if let Some(name) = keyval.name() {
        if let Some(key) = named_key(&name) {
            return key;
        }
        if let Some(key) = keymap::key(&name) {
            return key;
        }
    }
    Key::Other(keyval.into_glib())
}

fn named_key(name: &str) -> Option<Key> {
    Some(match name {
        "Escape" => Key::Escape,
        "Return" | "KP_Enter" => Key::Return,
        "Tab" => Key::Tab,
        "space" => Key::Space,
        "BackSpace" => Key::Backspace,
        "Delete" | "KP_Delete" => Key::Delete,
        "Left" | "KP_Left" => Key::Left,
        "Right" | "KP_Right" => Key::Right,
        "Up" | "KP_Up" => Key::Up,
        "Down" | "KP_Down" => Key::Down,
        "Home" | "KP_Home" => Key::Home,
        "End" | "KP_End" => Key::End,
        "Page_Up" | "KP_Page_Up" => Key::PageUp,
        "Page_Down" | "KP_Page_Down" => Key::PageDown,
        "Shift_L" | "Shift_R" => Key::Shift,
        "Control_L" | "Control_R" => Key::Control,
        "Alt_L" | "Alt_R" => Key::Alt,
        "Meta_L" | "Meta_R" | "Super_L" | "Super_R" => Key::Meta,
        "F1" => Key::F1,
        "F2" => Key::F2,
        "F3" => Key::F3,
        "F4" => Key::F4,
        "F5" => Key::F5,
        "F6" => Key::F6,
        "F7" => Key::F7,
        "F8" => Key::F8,
        "F9" => Key::F9,
        "F10" => Key::F10,
        "F11" => Key::F11,
        "F12" => Key::F12,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn recording_state() -> (InputState, Arc<Mutex<Vec<RenderInput>>>) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink: UpdateSink = {
            let events = events.clone();
            Arc::new(move |update| {
                if let RenderUpdate::Input(input) = update {
                    events.lock().unwrap_or_else(|e| e.into_inner()).push(input);
                }
            })
        };
        (
            InputState {
                updates: Some(sink),
                last_position: None,
                held_buttons: Vec::new(),
                marked: None,
            },
            events,
        )
    }

    #[test]
    fn preedit_updates_and_commits_track_the_composition() {
        let (mut input, events) = recording_state();
        input.preedit_changed("ni", Some(2));
        input.preedit_changed("你", Some(1));
        input.commit_text("你");
        // A composition that already committed must not cancel afterwards.
        input.preedit_changed("", None);
        input.preedit_changed("x", None);
        input.preedit_changed("", None);
        let events = events.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            *events,
            vec![
                RenderInput::Text {
                    text: "ni".into(),
                    composition: TextPhase::Preedit { cursor: Some(2) },
                },
                RenderInput::Text {
                    text: "你".into(),
                    composition: TextPhase::Preedit { cursor: Some(1) },
                },
                RenderInput::Text {
                    text: "你".into(),
                    composition: TextPhase::Commit,
                },
                RenderInput::Text {
                    text: "x".into(),
                    composition: TextPhase::Preedit { cursor: None },
                },
                RenderInput::Text {
                    text: "x".into(),
                    composition: TextPhase::Cancel,
                },
            ]
        );
    }

    #[test]
    fn plain_keys_commit_printable_text_only_without_chords() {
        let plain = Modifiers::default();
        let shifted = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        assert_eq!(printable_text(gdk::Key::a, plain), Some("a".into()));
        assert_eq!(printable_text(gdk::Key::A, shifted), Some("A".into()));
        assert_eq!(printable_text(gdk::Key::Escape, plain), None);
        assert_eq!(
            printable_text(
                gdk::Key::a,
                Modifiers {
                    control: true,
                    ..Modifiers::default()
                }
            ),
            None
        );
    }

    #[test]
    fn the_ime_commit_signal_forwards_committed_text() {
        crate::test_support::run(|| {
            let widget = RenderWidget::new();
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink: UpdateSink = {
                let events = events.clone();
                Arc::new(move |update| {
                    if let RenderUpdate::Input(input) = update {
                        events.lock().unwrap_or_else(|e| e.into_inner()).push(input);
                    }
                })
            };
            let handle = attach(&widget, Some(sink));
            handle.im.emit_by_name::<()>("commit", &[&"你好"]);
            let events = events.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(
                *events,
                vec![RenderInput::Text {
                    text: "你好".into(),
                    composition: TextPhase::Commit,
                }]
            );
        });
    }

    #[test]
    fn modifier_flags_map_to_the_portable_bits() {
        let state = gdk::ModifierType::SHIFT_MASK
            | gdk::ModifierType::CONTROL_MASK
            | gdk::ModifierType::SUPER_MASK;
        let modifiers = modifiers_from_state(state);
        assert!(modifiers.shift);
        assert!(modifiers.control);
        assert!(!modifiers.alt);
        assert!(modifiers.meta);
        assert!(modifiers_from_state(gdk::ModifierType::empty()).is_empty());
    }

    #[test]
    fn button_numbers_map_to_named_and_numbered_buttons() {
        assert_eq!(pointer_button(1), PointerButton::Left);
        assert_eq!(pointer_button(2), PointerButton::Middle);
        assert_eq!(pointer_button(3), PointerButton::Right);
        assert_eq!(pointer_button(8), PointerButton::Other(8));
    }

    #[test]
    fn gdk_keyvals_map_to_the_portable_keymap() {
        assert_eq!(key_from_keyval(gdk::Key::a), Key::A);
        assert_eq!(key_from_keyval(gdk::Key::A), Key::A);
        assert_eq!(key_from_keyval(gdk::Key::_1), Key::Digit1);
        assert_eq!(key_from_keyval(gdk::Key::Escape), Key::Escape);
        assert_eq!(key_from_keyval(gdk::Key::Left), Key::Left);
        assert_eq!(key_from_keyval(gdk::Key::Page_Up), Key::PageUp);
        assert_eq!(key_from_keyval(gdk::Key::F5), Key::F5);
        assert_eq!(key_from_keyval(gdk::Key::Shift_L), Key::Shift);
    }
}
