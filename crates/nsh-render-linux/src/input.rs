//! GTK input events mapped to the contract's device-neutral input.
//!
//! Pointer, touch, pen, scroll, key and focus input arrive through GTK 4
//! event controllers attached to the render widget — the NshView's
//! capture-phase handler lets press, motion and touch events through to a
//! hosted native widget. Positions are widget-relative logical points.
//!
//! Mouse, pen and touchscreen transitions are read from a
//! `EventControllerLegacy` in the capture phase, which reports each touch
//! contact as its own sequence and keeps pointer chords intact; an
//! `EventControllerMotion` handles mouse hover and leave. Positions are
//! widget-relative logical points. Pointer ids follow the contract: the
//! mouse is `PointerId(0)`, the pen `PointerId(1)` and touch contacts take
//! ids from 2.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use nsh_platform_linux::gtk4::{
    self as gtk, gdk,
    glib::{
        self,
        translate::{IntoGlib, ToGlibPtr},
    },
    graphene,
    prelude::*,
};
use nsh_render_component::keymap;
use nsh_render_core::{
    ButtonMask, GesturePhase, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, RenderInput, RenderUpdate, TextPhase, UpdateSink,
};

use crate::widget::RenderWidget;

/// The mouse's pointer: the contract reserves id 0 for it.
const MOUSE_POINTER: PointerId = PointerId(0);
/// The pen's pointer: non-mouse pointers take ids from 1.
const PEN_POINTER: PointerId = PointerId(1);
/// The first id a touch contact receives, after the mouse and the pen.
const FIRST_TOUCH_POINTER: u32 = 2;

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

    /// Detaches the input method and update channel when the host tears
    /// down, so a widget outliving the host receives no further input or
    /// IM callbacks.
    pub(crate) fn shutdown(&self) {
        self.cancel_all();
        self.im.focus_out();
        self.im.set_client_widget(None::<&gtk::Widget>);
        self.state.borrow_mut().updates = None;
    }
}

/// The last position and held buttons of a non-touch pointer (the mouse or
/// the pen).
struct PointerTrack {
    pointer: PointerId,
    device: PointerDevice,
    last_position: Option<[f32; 2]>,
    buttons: Vec<PointerButton>,
}

impl PointerTrack {
    fn new(pointer: PointerId, device: PointerDevice) -> Self {
        Self {
            pointer,
            device,
            last_position: None,
            buttons: Vec::new(),
        }
    }

    /// Replaces the last position and returns the movement from it.
    fn advance(&mut self, position: [f32; 2]) -> [f32; 2] {
        let delta = self.last_position.map_or([0.0; 2], |previous| {
            [position[0] - previous[0], position[1] - previous[1]]
        });
        self.last_position = Some(position);
        delta
    }

    fn mask(&self) -> ButtonMask {
        let mut mask = ButtonMask::NONE;
        for button in &self.buttons {
            mask.insert(*button);
        }
        mask
    }

    fn press(&mut self, button: PointerButton) {
        if !self.buttons.contains(&button) {
            self.buttons.push(button);
        }
    }

    fn release(&mut self, button: PointerButton) {
        self.buttons.retain(|held| *held != button);
    }

    fn clear(&mut self) -> Vec<PointerButton> {
        std::mem::take(&mut self.buttons)
    }

    /// Drops the last position (the pointer left the widget).
    fn leave(&mut self) -> Option<[f32; 2]> {
        self.last_position.take()
    }
}

/// The fields of one pointer transition that depend on the event rather
/// than on the pointer track's held buttons.
struct PointerSample {
    phase: PointerPhase,
    position: [f32; 2],
    delta: [f32; 2],
    button: Option<PointerButton>,
    modifiers: Modifiers,
    pressure: f32,
    tilt: [f32; 2],
}

/// A touch contact in progress.
struct TouchContact {
    key: TouchKey,
    pointer: PointerId,
    last_position: [f32; 2],
}

/// Identifies a GDK touch sequence by its opaque sequence pointer. The
/// address is stable for the contact's lifetime and only used as an
/// equality key; a contact's entry is removed when the sequence ends or is
/// cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TouchKey(usize);

impl TouchKey {
    fn of(event: &gdk::Event) -> Self {
        let sequence = event.event_sequence();
        let pointer: *const gdk::ffi::GdkEventSequence = sequence.to_glib_none().0;
        Self(pointer as usize)
    }
}

/// The pressure and tilt a pen event's axes report.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct PenAxes {
    /// The normalized pressure, when the device reports the axis.
    pressure: Option<f32>,
    /// The tilt on both axes, in `-1.0..=1.0`.
    tilt: [f32; 2],
}

impl PenAxes {
    fn of(event: &gdk::Event) -> Self {
        let axis = |axis: gdk::AxisUse, low: f32, high: f32| {
            event
                .axis(axis)
                .map(|value| value.clamp(f64::from(low), f64::from(high)) as f32)
        };
        Self {
            pressure: axis(gdk::AxisUse::Pressure, 0.0, 1.0),
            tilt: [
                axis(gdk::AxisUse::Xtilt, -1.0, 1.0).unwrap_or(0.0),
                axis(gdk::AxisUse::Ytilt, -1.0, 1.0).unwrap_or(0.0),
            ],
        }
    }
}

/// One viewport's pointer state and the update channel input is sent to.
pub(crate) struct InputState {
    updates: Option<UpdateSink>,
    mouse: PointerTrack,
    pen: PointerTrack,
    touches: Vec<TouchContact>,
    next_touch_pointer: u32,
    captured: bool,
    /// The current input-method composition's preedit text, if any.
    marked: Option<String>,
    /// Hardware keycodes currently held, mapped to the portable key they
    /// reported, for repeat detection and modifier post-transition state.
    held_keys: HashMap<u32, Key>,
    /// The previous cumulative scale and angle of the active pinch/rotate
    /// gesture, for incremental deltas.
    pinch_scale: f64,
    pinch_angle: f64,
    /// Whether the zoom and rotate sub-gestures are active; the Pinch
    /// stream emits Begin/End only on the combined inactive/active edge.
    zoom_active: bool,
    rotate_active: bool,
}

impl InputState {
    fn new(updates: Option<UpdateSink>) -> Self {
        Self {
            updates,
            mouse: PointerTrack::new(MOUSE_POINTER, PointerDevice::Mouse),
            pen: PointerTrack::new(PEN_POINTER, PointerDevice::Pen),
            touches: Vec::new(),
            next_touch_pointer: FIRST_TOUCH_POINTER,
            captured: false,
            marked: None,
            held_keys: HashMap::new(),
            pinch_scale: 1.0,
            pinch_angle: 0.0,
            zoom_active: false,
            rotate_active: false,
        }
    }

    fn send(&self, input: RenderInput) {
        if let Some(updates) = &self.updates {
            updates(RenderUpdate::Input(input));
        }
    }

    fn send_pointer(&self, track: &PointerTrack, sample: PointerSample) {
        let input = PointerInput {
            phase: sample.phase,
            position: sample.position,
            delta: sample.delta,
            button: sample.button,
            buttons: track.mask(),
            modifiers: sample.modifiers,
            pointer: track.pointer,
            device: track.device,
            pressure: sample.pressure,
            tilt: sample.tilt,
        };
        self.send(RenderInput::Pointer(input));
    }

    fn touch_transition(
        &self,
        pointer: PointerId,
        phase: PointerPhase,
        position: [f32; 2],
        delta: [f32; 2],
        modifiers: Modifiers,
        pressure: f32,
    ) {
        let input = PointerInput {
            phase,
            position,
            delta,
            button: None,
            buttons: ButtonMask::NONE,
            modifiers,
            pointer,
            device: PointerDevice::Touch,
            pressure,
            tilt: [0.0; 2],
        };
        self.send(RenderInput::Pointer(input));
    }

    /// Whether any pointer holds a button: capture follows the union of
    /// held buttons so releasing one device's button does not drop a
    /// capture another pointer still owns.
    fn any_buttons_held(&self) -> bool {
        !self.mouse.buttons.is_empty() || !self.pen.buttons.is_empty()
    }

    /// Reports a capture change to the consumer.
    fn update_capture(&mut self) {
        let captured = self.any_buttons_held();
        if captured != self.captured {
            self.captured = captured;
            self.send(RenderInput::Capture { captured });
        }
    }

    fn mouse_sample(
        phase: PointerPhase,
        position: [f32; 2],
        delta: [f32; 2],
        button: Option<PointerButton>,
        modifiers: Modifiers,
    ) -> PointerSample {
        PointerSample {
            phase,
            position,
            delta,
            button,
            modifiers,
            pressure: 0.0,
            tilt: [0.0; 2],
        }
    }

    /// A mouse button went down: track it, report the transition and take
    /// the capture when it is the first held button.
    fn mouse_down(&mut self, button: PointerButton, position: [f32; 2], modifiers: Modifiers) {
        self.mouse.press(button);
        let delta = self.mouse.advance(position);
        let sample =
            Self::mouse_sample(PointerPhase::Down, position, delta, Some(button), modifiers);
        self.send_pointer(&self.mouse, sample);
        self.update_capture();
    }

    /// A mouse button came up: stop tracking it, report the transition and
    /// release the capture when no button is held any more.
    fn mouse_up(&mut self, button: PointerButton, position: [f32; 2], modifiers: Modifiers) {
        self.mouse.release(button);
        let delta = self.mouse.advance(position);
        let sample = Self::mouse_sample(PointerPhase::Up, position, delta, Some(button), modifiers);
        self.send_pointer(&self.mouse, sample);
        self.update_capture();
    }

    fn mouse_move(&mut self, position: [f32; 2], modifiers: Modifiers) {
        let delta = self.mouse.advance(position);
        let sample = Self::mouse_sample(PointerPhase::Move, position, delta, None, modifiers);
        self.send_pointer(&self.mouse, sample);
    }

    fn mouse_enter(&mut self, position: [f32; 2], modifiers: Modifiers) {
        let _ = self.mouse.advance(position);
        let sample = Self::mouse_sample(PointerPhase::Enter, position, [0.0; 2], None, modifiers);
        self.send_pointer(&self.mouse, sample);
    }

    /// Drops the mouse's last position (the pointer left the widget).
    fn pointer_left(&mut self, modifiers: Modifiers) {
        if let Some(position) = self.mouse.leave() {
            let sample =
                Self::mouse_sample(PointerPhase::Leave, position, [0.0; 2], None, modifiers);
            self.send_pointer(&self.mouse, sample);
        }
    }

    /// The pressure and tilt a pen transition carries. A pen without a
    /// pressure axis reports a constant half pressure while its tip is in
    /// contact and no pressure otherwise.
    fn pen_metrics(&self, axes: PenAxes) -> (f32, [f32; 2]) {
        let in_contact = self.pen.buttons.contains(&PointerButton::Left);
        let pressure = axes.pressure.unwrap_or(if in_contact { 0.5 } else { 0.0 });
        (pressure, axes.tilt)
    }

    /// Reports the pen entering the widget once, before its first contact
    /// or hover motion.
    fn pen_enter(&mut self, position: [f32; 2], modifiers: Modifiers) {
        if self.pen.last_position.is_some() {
            return;
        }
        self.pen.last_position = Some(position);
        let sample = PointerSample {
            phase: PointerPhase::Enter,
            position,
            delta: [0.0; 2],
            button: None,
            modifiers,
            pressure: 0.0,
            tilt: [0.0; 2],
        };
        self.send_pointer(&self.pen, sample);
    }

    /// The pen touched the surface with `button` (the tip is the left
    /// button, side buttons are the other mouse buttons).
    fn pen_down(
        &mut self,
        button: PointerButton,
        position: [f32; 2],
        modifiers: Modifiers,
        axes: PenAxes,
    ) {
        self.pen_enter(position, modifiers);
        self.pen.press(button);
        let delta = self.pen.advance(position);
        let (pressure, tilt) = self.pen_metrics(axes);
        let sample = PointerSample {
            phase: PointerPhase::Down,
            position,
            delta,
            button: Some(button),
            modifiers,
            pressure,
            tilt,
        };
        self.send_pointer(&self.pen, sample);
        self.update_capture();
    }

    /// The pen moved, in contact or hovering.
    fn pen_move(&mut self, position: [f32; 2], modifiers: Modifiers, axes: PenAxes) {
        self.pen_enter(position, modifiers);
        let delta = self.pen.advance(position);
        let (pressure, tilt) = self.pen_metrics(axes);
        let sample = PointerSample {
            phase: PointerPhase::Move,
            position,
            delta,
            button: None,
            modifiers,
            pressure,
            tilt,
        };
        self.send_pointer(&self.pen, sample);
    }

    /// The pen released `button`.
    fn pen_up(
        &mut self,
        button: PointerButton,
        position: [f32; 2],
        modifiers: Modifiers,
        axes: PenAxes,
    ) {
        self.pen.release(button);
        let delta = self.pen.advance(position);
        let (pressure, tilt) = self.pen_metrics(axes);
        let sample = PointerSample {
            phase: PointerPhase::Up,
            position,
            delta,
            button: Some(button),
            modifiers,
            pressure,
            tilt,
        };
        self.send_pointer(&self.pen, sample);
        self.update_capture();
    }

    /// The pen left the widget's proximity.
    fn pen_leave(&mut self, modifiers: Modifiers) {
        if let Some(position) = self.pen.leave() {
            let sample = PointerSample {
                phase: PointerPhase::Leave,
                position,
                delta: [0.0; 2],
                button: None,
                modifiers,
                pressure: 0.0,
                tilt: [0.0; 2],
            };
            self.send_pointer(&self.pen, sample);
        }
    }

    /// Hands out the next touch pointer id, skipping any id still in use
    /// after the counter wraps.
    fn allocate_touch_pointer(&mut self) -> PointerId {
        loop {
            let pointer = PointerId(self.next_touch_pointer);
            self.next_touch_pointer = if self.next_touch_pointer == u32::MAX {
                FIRST_TOUCH_POINTER
            } else {
                self.next_touch_pointer + 1
            };
            if !self
                .touches
                .iter()
                .any(|contact| contact.pointer == pointer)
            {
                return pointer;
            }
        }
    }

    /// A touch contact began. Returns whether a new contact was tracked;
    /// a duplicate begin for an already tracked sequence is ignored.
    fn touch_down(
        &mut self,
        key: TouchKey,
        position: [f32; 2],
        modifiers: Modifiers,
        pressure: f32,
    ) -> bool {
        if self.touches.iter().any(|contact| contact.key == key) {
            return false;
        }
        let pointer = self.allocate_touch_pointer();
        self.touches.push(TouchContact {
            key,
            pointer,
            last_position: position,
        });
        self.touch_transition(
            pointer,
            PointerPhase::Down,
            position,
            [0.0; 2],
            modifiers,
            pressure,
        );
        true
    }

    /// An active touch contact moved; a move for an untracked sequence is
    /// ignored rather than starting a contact that never began.
    fn touch_update(
        &mut self,
        key: TouchKey,
        position: [f32; 2],
        modifiers: Modifiers,
        pressure: f32,
    ) {
        let Some(contact) = self.touches.iter_mut().find(|contact| contact.key == key) else {
            return;
        };
        let delta = [
            position[0] - contact.last_position[0],
            position[1] - contact.last_position[1],
        ];
        contact.last_position = position;
        let pointer = contact.pointer;
        self.touch_transition(
            pointer,
            PointerPhase::Move,
            position,
            delta,
            modifiers,
            pressure,
        );
    }

    /// A touch contact ended. An end for an untracked sequence is ignored:
    /// the contact was already cancelled and reported.
    fn touch_up(&mut self, key: TouchKey, position: [f32; 2], modifiers: Modifiers, pressure: f32) {
        let Some(index) = self.touches.iter().position(|contact| contact.key == key) else {
            return;
        };
        let contact = self.touches.remove(index);
        let delta = [
            position[0] - contact.last_position[0],
            position[1] - contact.last_position[1],
        ];
        self.touch_transition(
            contact.pointer,
            PointerPhase::Up,
            position,
            delta,
            modifiers,
            pressure,
        );
    }

    /// A touch contact was cancelled: report it at its last position and
    /// forget it.
    fn touch_cancel(&mut self, key: TouchKey) {
        let Some(index) = self.touches.iter().position(|contact| contact.key == key) else {
            return;
        };
        let contact = self.touches.remove(index);
        self.touch_transition(
            contact.pointer,
            PointerPhase::Cancel,
            contact.last_position,
            [0.0; 2],
            Modifiers::default(),
            0.0,
        );
    }

    /// Reports a cancel for every active touch contact.
    fn cancel_touches(&mut self) {
        let contacts = std::mem::take(&mut self.touches);
        for contact in contacts {
            self.touch_transition(
                contact.pointer,
                PointerPhase::Cancel,
                contact.last_position,
                [0.0; 2],
                Modifiers::default(),
                0.0,
            );
        }
    }

    /// Cancels every held button of the mouse or pen, reporting the
    /// pointer cancel and updating the capture.
    fn cancel_buttons(&mut self, pen: bool) {
        let held = if pen {
            self.pen.clear()
        } else {
            self.mouse.clear()
        };
        for button in held {
            let track = if pen { &self.pen } else { &self.mouse };
            let position = track.last_position.unwrap_or([0.0; 2]);
            let sample = PointerSample {
                phase: PointerPhase::Cancel,
                position,
                delta: [0.0; 2],
                button: Some(button),
                modifiers: Modifiers::default(),
                pressure: 0.0,
                tilt: [0.0; 2],
            };
            self.send_pointer(track, sample);
        }
        self.update_capture();
    }

    /// Cancels every held button and touch contact and releases the pointer
    /// capture: used when the widget is hidden, leaves the window, or loses
    /// focus.
    pub(crate) fn cancel_all(&mut self) {
        self.held_keys.clear();
        self.cancel_touches();
        self.cancel_buttons(false);
        self.cancel_buttons(true);
        if self.zoom_active || self.rotate_active {
            let position = self.scroll_position();
            self.zoom_active = false;
            self.rotate_active = false;
            self.pinch_scale = 1.0;
            self.pinch_angle = 0.0;
            self.send(RenderInput::Pinch {
                phase: GesturePhase::End,
                position,
                magnification: 0.0,
                rotation: 0.0,
            });
        }
    }

    /// Where scroll events that carry no position of their own are
    /// reported: the last mouse position, or the pen's if the mouse has
    /// never been over the widget.
    fn scroll_position(&self) -> [f32; 2] {
        self.mouse
            .last_position
            .or(self.pen.last_position)
            .unwrap_or([0.0, 0.0])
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

    /// Records one key press: repeated hardware keycodes become Repeat, a
    /// modifier key reports the post-transition modifier set.
    fn key_pressed(
        &mut self,
        keycode: u32,
        key: Key,
        modifiers: Modifiers,
    ) -> (KeyPhase, Modifiers) {
        let repeated = self.held_keys.insert(keycode, key).is_some();
        let phase = if repeated {
            KeyPhase::Repeat
        } else {
            KeyPhase::Down
        };
        let modifiers = self.adjust_modifier(modifiers, key, true);
        self.send(RenderInput::Key {
            phase,
            key,
            modifiers,
        });
        (phase, modifiers)
    }

    /// Records one key release, reporting the post-transition modifier set
    /// when the released key is itself a modifier.
    fn key_released(&mut self, keycode: u32, key: Key, modifiers: Modifiers) -> Modifiers {
        self.held_keys.remove(&keycode);
        let modifiers = self.adjust_modifier(modifiers, key, false);
        self.send(RenderInput::Key {
            phase: KeyPhase::Up,
            key,
            modifiers,
        });
        modifiers
    }

    fn adjust_modifier(&self, mut modifiers: Modifiers, key: Key, pressed: bool) -> Modifiers {
        if !matches!(key, Key::Shift | Key::Control | Key::Alt | Key::Meta) {
            return modifiers;
        }
        let still_held = pressed || self.held_keys.values().any(|held| *held == key);
        match key {
            Key::Shift => modifiers.shift = still_held,
            Key::Control => modifiers.control = still_held,
            Key::Alt => modifiers.alt = still_held,
            Key::Meta => modifiers.meta = still_held,
            _ => {}
        }
        modifiers
    }

    /// Reports the start of the zoom sub-gesture, emitting the Pinch stream's
    /// `Begin` only when neither gesture was active.
    fn gesture_zoom_begin(&mut self, position: [f32; 2]) {
        self.pinch_scale = 1.0;
        let was_active = self.zoom_active || self.rotate_active;
        self.zoom_active = true;
        if !was_active {
            self.send(RenderInput::Pinch {
                phase: GesturePhase::Begin,
                position,
                magnification: 0.0,
                rotation: 0.0,
            });
        }
    }

    /// Reports the start of the rotate sub-gesture, emitting the Pinch
    /// stream's `Begin` only when neither gesture was active.
    fn gesture_rotate_begin(&mut self, position: [f32; 2]) {
        self.pinch_angle = 0.0;
        let was_active = self.zoom_active || self.rotate_active;
        self.rotate_active = true;
        if !was_active {
            self.send(RenderInput::Pinch {
                phase: GesturePhase::Begin,
                position,
                magnification: 0.0,
                rotation: 0.0,
            });
        }
    }

    fn gesture_scale(&mut self, position: [f32; 2], scale: f64) {
        let magnification = if self.pinch_scale > 0.0 && scale.is_finite() && scale > 0.0 {
            (scale / self.pinch_scale) - 1.0
        } else {
            0.0
        };
        if scale.is_finite() && scale > 0.0 {
            self.pinch_scale = scale;
        }
        self.send(RenderInput::Pinch {
            phase: GesturePhase::Change,
            position,
            magnification: magnification as f32,
            rotation: 0.0,
        });
    }

    fn gesture_rotate(&mut self, position: [f32; 2], angle_delta: f64) {
        let mut delta = (angle_delta - self.pinch_angle) % std::f64::consts::TAU;
        if delta <= -std::f64::consts::PI {
            delta += std::f64::consts::TAU;
        } else if delta > std::f64::consts::PI {
            delta -= std::f64::consts::TAU;
        }
        let rotation = delta.to_degrees();
        self.pinch_angle = angle_delta;
        self.send(RenderInput::Pinch {
            phase: GesturePhase::Change,
            position,
            magnification: 0.0,
            rotation: rotation as f32,
        });
    }

    fn gesture_zoom_end(&mut self, position: [f32; 2]) {
        if !self.zoom_active {
            return;
        }
        self.zoom_active = false;
        if !self.rotate_active {
            self.send(RenderInput::Pinch {
                phase: GesturePhase::End,
                position,
                magnification: 0.0,
                rotation: 0.0,
            });
        }
    }

    fn gesture_rotate_end(&mut self, position: [f32; 2]) {
        if !self.rotate_active {
            return;
        }
        self.rotate_active = false;
        if !self.zoom_active {
            self.send(RenderInput::Pinch {
                phase: GesturePhase::End,
                position,
                magnification: 0.0,
                rotation: 0.0,
            });
        }
    }
}

/// Attaches the controllers to `widget` and returns the input handle so the
/// host can cancel held buttons and compositions on visibility or focus loss.
pub(crate) fn attach(widget: &RenderWidget, updates: Option<UpdateSink>) -> InputHandle {
    let state = Rc::new(RefCell::new(InputState::new(updates)));

    // Mouse buttons, pen and touchscreen events: GDK reports pen tool
    // events as button and motion events tagged with the pen device and
    // tool, and each touch contact as its own touch event sequence. Reading
    // them from a legacy controller in the capture phase gives every contact
    // its own pointer and handles simultaneous mouse button chords without
    // a single-button gesture swallowing additional buttons.
    let legacy = gtk::EventControllerLegacy::new();
    legacy.set_propagation_phase(gtk::PropagationPhase::Capture);
    legacy.connect_event({
        let state = state.clone();
        let widget = widget.downgrade();
        move |_controller, event| {
            if let Some(widget) = widget.upgrade() {
                pointer_event(&widget, &state, event);
            }
            glib::Propagation::Proceed
        }
    });
    widget.add_controller(legacy);

    // Mouse hover and movement.
    let motion = gtk::EventControllerMotion::new();
    motion.connect_enter({
        let state = state.clone();
        move |controller, x, y| {
            if !mouse_controller_event(controller) {
                return;
            }
            let modifiers = modifiers_from_state(controller.current_event_state());
            state
                .borrow_mut()
                .mouse_enter([x as f32, y as f32], modifiers);
        }
    });
    motion.connect_leave({
        let state = state.clone();
        move |controller| {
            if let Some(event) = controller.current_event()
                && event.is_pointer_emulated()
            {
                return;
            }
            let modifiers = modifiers_from_state(controller.current_event_state());
            let mut input = state.borrow_mut();
            if mouse_controller_event(controller) {
                input.pointer_left(modifiers);
            }
            if pen_controller_event(controller) {
                input.pen_leave(modifiers);
            }
        }
    });
    motion.connect_motion({
        let state = state.clone();
        move |controller, x, y| {
            if !mouse_controller_event(controller) {
                return;
            }
            let modifiers = modifiers_from_state(controller.current_event_state());
            state
                .borrow_mut()
                .mouse_move([x as f32, y as f32], modifiers);
        }
    });
    widget.add_controller(motion);

    // Scroll wheel / trackpad.
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::BOTH_AXES);
    scroll.connect_scroll({
        let state = state.clone();
        move |controller, dx, dy| {
            let input = state.borrow();
            let position = input.scroll_position();
            let precise = matches!(controller.unit(), gdk::ScrollUnit::Surface);
            // Discrete wheels report notches; a line is about 33 logical
            // points, matching the web host's wheel conversion.
            let factor = if precise { 1.0 } else { 33.0 };
            input.send(RenderInput::Scroll {
                position,
                delta: [(dx * factor) as f32, (dy * factor) as f32],
                precise,
                modifiers: modifiers_from_state(controller.current_event_state()),
            });
            glib::Propagation::Proceed
        }
    });
    widget.add_controller(scroll);

    // Pinch and rotation touch gestures.
    let zoom = gtk::GestureZoom::new();
    zoom.connect_begin({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_zoom_begin(position);
        }
    });
    zoom.connect_scale_changed({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, scale| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_scale(position, scale);
        }
    });
    zoom.connect_end({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_zoom_end(position);
        }
    });
    zoom.connect_cancel({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_zoom_end(position);
        }
    });
    widget.add_controller(zoom);
    let rotate = gtk::GestureRotate::new();
    rotate.connect_begin({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_rotate_begin(position);
        }
    });
    rotate.connect_angle_changed({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _angle, angle_delta| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_rotate(position, angle_delta);
        }
    });
    rotate.connect_end({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_rotate_end(position);
        }
    });
    rotate.connect_cancel({
        let state = state.clone();
        let widget = widget.downgrade();
        move |controller, _sequence| {
            let position =
                gesture_position(&widget, controller, || state.borrow().scroll_position());
            state.borrow_mut().gesture_rotate_end(position);
        }
    });
    widget.add_controller(rotate);

    // Input method: committed and preedit text arrive on the context's own
    // signals, and key presses are offered to it explicitly so a consumed
    // key still reaches the portable `Key` path first.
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
    im.connect_preedit_end({
        let state = state.clone();
        move |_im| {
            state.borrow_mut().cancel_composition();
        }
    });

    // Keyboard.
    let key = gtk::EventControllerKey::new();
    key.connect_key_pressed({
        let state = state.clone();
        let im = im.clone();
        move |controller, keyval, keycode, modifier_state| {
            let key = key_from_event(keycode, keyval);
            let modifiers = modifiers_from_state(modifier_state);
            let (_, modifiers) = state.borrow_mut().key_pressed(keycode, key, modifiers);
            let consumed = controller
                .current_event()
                .is_some_and(|event| im.filter_keypress(&event));
            if !consumed && let Some(text) = printable_text(keyval, modifiers) {
                state.borrow_mut().commit_text(&text);
            }
            if consumed || is_focus_key(key) {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    key.connect_key_released({
        let state = state.clone();
        let im = im.clone();
        move |controller, keyval, keycode, modifier_state| {
            let key = key_from_event(keycode, keyval);
            let modifiers = modifiers_from_state(modifier_state);
            state.borrow_mut().key_released(keycode, key, modifiers);
            if let Some(event) = controller.current_event() {
                let _ = im.filter_keypress(&event);
            }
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

/// The position of a gesture controller's current event in widget-logical
/// coordinates. A trackpad gesture carries no event position; fall back to
/// the controller's bounding-box centre and then the last scroll position.
fn gesture_position(
    widget: &glib::WeakRef<RenderWidget>,
    controller: &(impl EventControllerExt + GestureExt),
    fallback: impl FnOnce() -> [f32; 2],
) -> [f32; 2] {
    if let Some(event) = controller.current_event()
        && let Some(widget) = widget.upgrade()
        && let Some(position) = widget_position(&widget, &event)
    {
        return position;
    }
    if let Some((x, y)) = controller.bounding_box_center() {
        return [x as f32, y as f32];
    }
    fallback()
}

/// Handles mouse button chords, pen and touchscreen events read from the
/// legacy controller. Emulated pointer events from a touchscreen are ignored
/// so a touch is reported once, as a touch contact.
fn pointer_event(widget: &RenderWidget, state: &Rc<RefCell<InputState>>, event: &gdk::Event) {
    use gdk::EventType as T;
    if event.is_pointer_emulated() {
        return;
    }
    match event.event_type() {
        T::GrabBroken => state.borrow_mut().cancel_all(),
        T::ButtonPress if is_mouse_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let Some(button) = event_button(event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            state.borrow_mut().mouse_down(button, position, modifiers);
            let _ = widget.grab_focus();
        }
        T::ButtonRelease if is_mouse_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let Some(button) = event_button(event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            state.borrow_mut().mouse_up(button, position, modifiers);
        }
        T::TouchCancel => state.borrow_mut().touch_cancel(TouchKey::of(event)),
        ty @ (T::TouchBegin | T::TouchUpdate | T::TouchEnd) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let key = TouchKey::of(event);
            let modifiers = modifiers_from_state(event.modifier_state());
            let pressure = touch_pressure(event);
            let mut input = state.borrow_mut();
            let begun = match ty {
                T::TouchBegin => input.touch_down(key, position, modifiers, pressure),
                T::TouchUpdate => {
                    input.touch_update(key, position, modifiers, pressure);
                    false
                }
                T::TouchEnd => {
                    input.touch_up(key, position, modifiers, pressure);
                    false
                }
                _ => false,
            };
            drop(input);
            if begun {
                let _ = widget.grab_focus();
            }
        }
        T::ButtonPress if is_pen_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let Some(button) = event_button(event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            let axes = PenAxes::of(event);
            state
                .borrow_mut()
                .pen_down(button, position, modifiers, axes);
            let _ = widget.grab_focus();
        }
        T::ButtonRelease if is_pen_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let Some(button) = event_button(event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            let axes = PenAxes::of(event);
            state.borrow_mut().pen_up(button, position, modifiers, axes);
        }
        T::MotionNotify if is_pen_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            let axes = PenAxes::of(event);
            state.borrow_mut().pen_move(position, modifiers, axes);
        }
        T::ProximityIn if is_pen_event(event) => {
            let Some(position) = widget_position(widget, event) else {
                return;
            };
            let modifiers = modifiers_from_state(event.modifier_state());
            state.borrow_mut().pen_enter(position, modifiers);
        }
        T::ProximityOut if is_pen_event(event) => {
            let modifiers = modifiers_from_state(event.modifier_state());
            let mut input = state.borrow_mut();
            input.cancel_buttons(true);
            input.pen_leave(modifiers);
        }
        _ => {}
    }
}

/// Converts the event's surface position into widget-relative logical
/// points.
fn widget_position(widget: &RenderWidget, event: &gdk::Event) -> Option<[f32; 2]> {
    let (x, y) = event.position()?;
    let native = widget.native()?;
    if event.surface() != native.surface() {
        return None;
    }
    let (offset_x, offset_y) = native.surface_transform();
    let point = native.compute_point(
        widget,
        &graphene::Point::new((x - offset_x) as f32, (y - offset_y) as f32),
    )?;
    Some([point.x(), point.y()])
}

fn event_button(event: &gdk::Event) -> Option<PointerButton> {
    event
        .downcast_ref::<gdk::ButtonEvent>()
        .map(|button| pointer_button(button.button()))
}

fn touch_pressure(event: &gdk::Event) -> f32 {
    event
        .axis(gdk::AxisUse::Pressure)
        .map_or(0.0, |value| value.clamp(0.0, 1.0) as f32)
}

fn is_pen_tool(tool: gdk::DeviceToolType) -> bool {
    matches!(
        tool,
        gdk::DeviceToolType::Pen
            | gdk::DeviceToolType::Eraser
            | gdk::DeviceToolType::Pencil
            | gdk::DeviceToolType::Brush
            | gdk::DeviceToolType::Airbrush
    )
}

fn is_pen_event(event: &gdk::Event) -> bool {
    let source = event
        .device()
        .is_some_and(|device| device.source() == gdk::InputSource::Pen);
    let tool = event
        .device_tool()
        .is_some_and(|tool| is_pen_tool(tool.tool_type()));
    source || tool
}

/// Whether a legacy-controller event is a mouse button belonging to the
/// mouse (pen and touchscreen events are handled separately).
fn is_mouse_event(event: &gdk::Event) -> bool {
    if event.is_pointer_emulated() || is_pen_event(event) {
        return false;
    }
    event.device().is_some_and(|device| {
        is_mouse_source(device.source())
            && !device
                .device_tool()
                .is_some_and(|tool| is_pen_tool(tool.tool_type()))
    })
}

fn is_mouse_source(source: gdk::InputSource) -> bool {
    !matches!(
        source,
        gdk::InputSource::Pen
            | gdk::InputSource::Touchscreen
            | gdk::InputSource::TabletPad
            | gdk::InputSource::Keyboard
    )
}

/// Whether the event behind a mouse controller belongs to the mouse. Touch
/// and pen events reach the same controllers and are skipped here: they are
/// handled by the legacy controller.
fn mouse_controller_event(controller: &impl EventControllerExt) -> bool {
    if let Some(event) = controller.current_event()
        && (event.is_pointer_emulated() || is_pen_event(&event))
    {
        return false;
    }
    controller.current_event_device().is_none_or(|device| {
        is_mouse_source(device.source())
            && !device
                .device_tool()
                .is_some_and(|tool| is_pen_tool(tool.tool_type()))
    })
}

/// Whether the event behind a controller belongs to a pen.
fn pen_controller_event(controller: &impl EventControllerExt) -> bool {
    if let Some(event) = controller.current_event() {
        if event.is_pointer_emulated() {
            return false;
        }
        if is_pen_event(&event) {
            return true;
        }
    }
    controller.current_event_device().is_some_and(|device| {
        device.source() == gdk::InputSource::Pen
            || device
                .device_tool()
                .is_some_and(|tool| is_pen_tool(tool.tool_type()))
    })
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

/// Maps a hardware key event to the portable [`Key`], preferring the
/// physical XKB keycode when it names a portable key and falling back to the
/// composed keyval for layouts and keys outside the physical map.
pub(crate) fn key_from_event(keycode: u32, keyval: gdk::Key) -> Key {
    key_from_keycode(keycode).unwrap_or_else(|| key_from_keyval(keyval))
}

/// Maps an XKB hardware keycode to the portable [`Key`], or `None` when the
/// keycode is outside the portable keymap.
pub(crate) fn key_from_keycode(keycode: u32) -> Option<Key> {
    Some(match keycode {
        9 => Key::Escape,
        10 => Key::Digit1,
        11 => Key::Digit2,
        12 => Key::Digit3,
        13 => Key::Digit4,
        14 => Key::Digit5,
        15 => Key::Digit6,
        16 => Key::Digit7,
        17 => Key::Digit8,
        18 => Key::Digit9,
        19 => Key::Digit0,
        22 => Key::Backspace,
        23 => Key::Tab,
        24 => Key::Q,
        25 => Key::W,
        26 => Key::E,
        27 => Key::R,
        28 => Key::T,
        29 => Key::Y,
        30 => Key::U,
        31 => Key::I,
        32 => Key::O,
        33 => Key::P,
        36 => Key::Return,
        37 => Key::Control,
        38 => Key::A,
        39 => Key::S,
        40 => Key::D,
        41 => Key::F,
        42 => Key::G,
        43 => Key::H,
        44 => Key::J,
        45 => Key::K,
        46 => Key::L,
        50 => Key::Shift,
        52 => Key::Z,
        53 => Key::X,
        54 => Key::C,
        55 => Key::V,
        56 => Key::B,
        57 => Key::N,
        58 => Key::M,
        62 => Key::Shift,
        64 => Key::Alt,
        65 => Key::Space,
        67 => Key::F1,
        68 => Key::F2,
        69 => Key::F3,
        70 => Key::F4,
        71 => Key::F5,
        72 => Key::F6,
        73 => Key::F7,
        74 => Key::F8,
        75 => Key::F9,
        76 => Key::F10,
        79 => Key::Digit7,
        80 => Key::Digit8,
        81 => Key::Digit9,
        83 => Key::Digit4,
        84 => Key::Digit5,
        85 => Key::Digit6,
        87 => Key::Digit1,
        88 => Key::Digit2,
        89 => Key::Digit3,
        90 => Key::Digit0,
        95 => Key::F11,
        96 => Key::F12,
        104 => Key::Return,
        105 => Key::Control,
        108 => Key::Alt,
        110 => Key::Home,
        111 => Key::Up,
        112 => Key::PageUp,
        113 => Key::Left,
        114 => Key::Right,
        115 => Key::End,
        116 => Key::Down,
        117 => Key::PageDown,
        119 => Key::Delete,
        133 | 134 => Key::Meta,
        _ => return None,
    })
}

/// Whether a key is consumed by the viewport and must not move GTK focus.
fn is_focus_key(key: Key) -> bool {
    matches!(
        key,
        Key::Tab
            | Key::Escape
            | Key::Return
            | Key::Space
            | Key::Backspace
            | Key::Delete
            | Key::Left
            | Key::Right
            | Key::Up
            | Key::Down
            | Key::Home
            | Key::End
            | Key::PageUp
            | Key::PageDown
    )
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
        "Return" | "KP_Enter" | "ISO_Enter" => Key::Return,
        "Tab" | "ISO_Left_Tab" | "KP_Tab" => Key::Tab,
        "space" | "KP_Space" => Key::Space,
        "KP_0" => Key::Digit0,
        "KP_1" => Key::Digit1,
        "KP_2" => Key::Digit2,
        "KP_3" => Key::Digit3,
        "KP_4" => Key::Digit4,
        "KP_5" => Key::Digit5,
        "KP_6" => Key::Digit6,
        "KP_7" => Key::Digit7,
        "KP_8" => Key::Digit8,
        "KP_9" => Key::Digit9,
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
        (InputState::new(Some(sink)), events)
    }

    fn recorded(events: &Arc<Mutex<Vec<RenderInput>>>) -> Vec<RenderInput> {
        events.lock().unwrap_or_else(|e| e.into_inner()).clone()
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
        assert_eq!(key_from_keyval(gdk::Key::ISO_Left_Tab), Key::Tab);
        assert_eq!(key_from_keyval(gdk::Key::ISO_Enter), Key::Return);
        assert_eq!(key_from_keyval(gdk::Key::KP_Space), Key::Space);
        assert_eq!(key_from_keyval(gdk::Key::KP_5), Key::Digit5);
    }

    #[test]
    fn physical_keycodes_map_before_the_composed_keyval() {
        // XKB keycodes: 38 is A, 65 is Space, 113 is Left.
        assert_eq!(key_from_event(38, gdk::Key::Cyrillic_a), Key::A);
        assert_eq!(key_from_event(65, gdk::Key::KP_Space), Key::Space);
        assert_eq!(key_from_event(113, gdk::Key::Left), Key::Left);
        assert_eq!(key_from_event(104, gdk::Key::Return), Key::Return);
        // A keycode outside the map falls back to the keyval.
        assert_eq!(key_from_event(999, gdk::Key::Escape), Key::Escape);
    }

    #[test]
    fn held_keycodes_emit_repeat_and_modifiers_report_post_transition_state() {
        let (mut input, events) = recording_state();
        let plain = Modifiers::default();
        let (phase, _) = input.key_pressed(38, Key::A, plain);
        assert_eq!(phase, KeyPhase::Down);
        let (phase, _) = input.key_pressed(38, Key::A, plain);
        assert_eq!(phase, KeyPhase::Repeat);
        input.key_released(38, Key::A, plain);
        // A modifier press reports itself held; releasing it clears the bit
        // only when the other side is not held.
        let (_, modifiers) = input.key_pressed(50, Key::Shift, plain);
        assert!(modifiers.shift);
        let modifiers = input.key_released(50, Key::Shift, plain);
        assert!(!modifiers.shift);
        let (_, modifiers) = input.key_pressed(50, Key::Shift, plain);
        assert!(modifiers.shift);
        let (_, modifiers) = input.key_pressed(62, Key::Shift, modifiers);
        assert!(modifiers.shift);
        let modifiers = input.key_released(50, Key::Shift, modifiers);
        assert!(modifiers.shift, "the right shift is still held");
        let modifiers = input.key_released(62, Key::Shift, modifiers);
        assert!(!modifiers.shift);
        let events = recorded(&events);
        assert!(matches!(
            events[1],
            RenderInput::Key {
                phase: KeyPhase::Repeat,
                key: Key::A,
                ..
            }
        ));
    }

    #[test]
    fn pointer_leave_keeps_buttons_and_enter_has_zero_delta() {
        let (mut input, events) = recording_state();
        let plain = Modifiers::default();
        input.mouse_enter([4.0, 5.0], plain);
        input.mouse_down(PointerButton::Left, [6.0, 7.0], plain);
        input.pointer_left(plain);
        let events = recorded(&events);
        let enter = pointer_at(&events, 0);
        assert_eq!(enter.delta, [0.0, 0.0]);
        let leave = events
            .iter()
            .rev()
            .find_map(|event| match event {
                RenderInput::Pointer(pointer) if pointer.phase == PointerPhase::Leave => {
                    Some(*pointer)
                }
                _ => None,
            })
            .expect("a mouse leave");
        assert_eq!(leave.position, [6.0, 7.0]);
        assert!(leave.buttons.contains(PointerButton::Left));
    }

    fn pointer_at(events: &[RenderInput], index: usize) -> PointerInput {
        match &events[index] {
            RenderInput::Pointer(pointer) => *pointer,
            other => panic!("expected pointer input at {index}, got {other:?}"),
        }
    }

    #[test]
    fn mouse_transitions_keep_their_capture_and_deltas() {
        let (mut input, events) = recording_state();
        let modifiers = Modifiers::default();
        input.mouse_enter([10.0, 10.0], modifiers);
        input.mouse_down(PointerButton::Left, [12.0, 13.0], modifiers);
        input.mouse_move([15.0, 17.0], modifiers);
        input.mouse_up(PointerButton::Left, [16.0, 17.0], modifiers);
        input.pointer_left(modifiers);
        let events = recorded(&events);
        assert_eq!(events.len(), 7);
        let enter = pointer_at(&events, 0);
        assert_eq!(enter.phase, PointerPhase::Enter);
        assert_eq!(enter.device, PointerDevice::Mouse);
        assert_eq!(enter.pointer, PointerId(0));
        let down = pointer_at(&events, 1);
        assert_eq!(down.phase, PointerPhase::Down);
        assert_eq!(down.button, Some(PointerButton::Left));
        assert!(down.buttons.contains(PointerButton::Left));
        assert_eq!(down.delta, [2.0, 3.0]);
        assert_eq!(events[2], RenderInput::Capture { captured: true });
        let moved = pointer_at(&events, 3);
        assert_eq!(moved.phase, PointerPhase::Move);
        assert_eq!(moved.delta, [3.0, 4.0]);
        let up = pointer_at(&events, 4);
        assert_eq!(up.phase, PointerPhase::Up);
        assert!(!up.buttons.contains(PointerButton::Left));
        assert_eq!(up.delta, [1.0, 0.0]);
        assert_eq!(events[5], RenderInput::Capture { captured: false });
        let leave = pointer_at(&events, 6);
        assert_eq!(leave.phase, PointerPhase::Leave);
        assert_eq!(leave.position, [16.0, 17.0]);
    }

    #[test]
    fn pen_events_carry_pressure_tilt_and_a_pen_pointer_id() {
        let (mut input, events) = recording_state();
        let plain = Modifiers::default();
        let shifted = Modifiers {
            shift: true,
            ..Modifiers::default()
        };
        input.pen_move([5.0, 5.0], plain, PenAxes::default());
        input.pen_down(
            PointerButton::Left,
            [8.0, 9.0],
            shifted,
            PenAxes {
                pressure: Some(0.7),
                tilt: [0.3, -0.4],
            },
        );
        input.pen_move(
            [10.0, 12.0],
            shifted,
            PenAxes {
                pressure: Some(0.8),
                tilt: [0.1, -0.2],
            },
        );
        input.pen_up(
            PointerButton::Left,
            [11.0, 12.0],
            shifted,
            PenAxes {
                pressure: Some(0.0),
                tilt: [0.1, -0.2],
            },
        );
        input.pen_leave(shifted);
        let events = recorded(&events);
        assert_eq!(events.len(), 8);
        let enter = pointer_at(&events, 0);
        assert_eq!(enter.phase, PointerPhase::Enter);
        assert_eq!(enter.device, PointerDevice::Pen);
        assert_eq!(enter.pointer, PointerId(1));
        assert_eq!(enter.position, [5.0, 5.0]);
        assert_eq!(enter.pressure, 0.0);
        let hover = pointer_at(&events, 1);
        assert_eq!(hover.phase, PointerPhase::Move);
        assert_eq!(hover.delta, [0.0, 0.0]);
        assert_eq!(hover.pressure, 0.0);
        assert_eq!(hover.tilt, [0.0, 0.0]);
        let down = pointer_at(&events, 2);
        assert_eq!(down.phase, PointerPhase::Down);
        assert_eq!(down.device, PointerDevice::Pen);
        assert_eq!(down.pointer, PointerId(1));
        assert_eq!(down.delta, [3.0, 4.0]);
        assert_eq!(down.button, Some(PointerButton::Left));
        assert!(down.buttons.contains(PointerButton::Left));
        assert_eq!(down.modifiers, shifted);
        assert_eq!(down.pressure, 0.7);
        assert_eq!(down.tilt, [0.3, -0.4]);
        assert_eq!(events[3], RenderInput::Capture { captured: true });
        let moved = pointer_at(&events, 4);
        assert_eq!(moved.phase, PointerPhase::Move);
        assert_eq!(moved.delta, [2.0, 3.0]);
        assert_eq!(moved.button, None);
        assert!(moved.buttons.contains(PointerButton::Left));
        assert_eq!(moved.pressure, 0.8);
        assert_eq!(moved.tilt, [0.1, -0.2]);
        let up = pointer_at(&events, 5);
        assert_eq!(up.phase, PointerPhase::Up);
        assert_eq!(up.delta, [1.0, 0.0]);
        assert_eq!(up.button, Some(PointerButton::Left));
        assert!(!up.buttons.contains(PointerButton::Left));
        assert_eq!(up.pressure, 0.0);
        assert_eq!(events[6], RenderInput::Capture { captured: false });
        let leave = pointer_at(&events, 7);
        assert_eq!(leave.phase, PointerPhase::Leave);
        assert_eq!(leave.device, PointerDevice::Pen);
        assert_eq!(leave.pointer, PointerId(1));
        assert_eq!(leave.position, [11.0, 12.0]);
    }

    #[test]
    fn a_pen_without_a_pressure_axis_reports_half_pressure_in_contact() {
        let (mut input, events) = recording_state();
        input.pen_down(
            PointerButton::Left,
            [1.0, 1.0],
            Modifiers::default(),
            PenAxes::default(),
        );
        let events = recorded(&events);
        let down = events
            .iter()
            .find_map(|event| match event {
                RenderInput::Pointer(pointer) if pointer.phase == PointerPhase::Down => {
                    Some(*pointer)
                }
                _ => None,
            })
            .expect("a pen down transition");
        assert_eq!(down.pressure, 0.5);
        assert_eq!(down.tilt, [0.0, 0.0]);
    }

    #[test]
    fn touch_contacts_get_distinct_ids_and_carry_no_buttons() {
        let (mut input, events) = recording_state();
        let plain = Modifiers::default();
        assert!(input.touch_down(TouchKey(1), [10.0, 10.0], plain, 0.4));
        assert!(input.touch_down(TouchKey(2), [50.0, 60.0], plain, 0.6));
        // A duplicate begin for a tracked sequence must not allocate a new
        // pointer or report a second down.
        assert!(!input.touch_down(TouchKey(1), [99.0, 99.0], plain, 0.9));
        input.touch_update(TouchKey(1), [12.0, 14.0], plain, 0.45);
        input.touch_up(TouchKey(2), [51.0, 60.0], plain, 0.0);
        input.touch_cancel(TouchKey(1));
        // An end for a sequence this view never tracked is ignored.
        input.touch_up(TouchKey(9), [0.0, 0.0], plain, 0.0);
        assert!(input.touch_down(TouchKey(3), [20.0, 20.0], plain, 0.2));
        let events = recorded(&events);
        assert_eq!(events.len(), 6);
        assert!(
            events
                .iter()
                .all(|event| matches!(event, RenderInput::Pointer(_)))
        );
        let first = pointer_at(&events, 0);
        assert_eq!(first.phase, PointerPhase::Down);
        assert_eq!(first.device, PointerDevice::Touch);
        assert_eq!(first.pointer, PointerId(2));
        assert_eq!(first.position, [10.0, 10.0]);
        assert_eq!(first.delta, [0.0, 0.0]);
        assert_eq!(first.button, None);
        assert_eq!(first.buttons, ButtonMask::NONE);
        assert_eq!(first.pressure, 0.4);
        let second = pointer_at(&events, 1);
        assert_eq!(second.phase, PointerPhase::Down);
        assert_eq!(second.pointer, PointerId(3));
        assert_eq!(second.position, [50.0, 60.0]);
        assert_eq!(second.pressure, 0.6);
        let moved = pointer_at(&events, 2);
        assert_eq!(moved.phase, PointerPhase::Move);
        assert_eq!(moved.pointer, PointerId(2));
        assert_eq!(moved.delta, [2.0, 4.0]);
        assert_eq!(moved.buttons, ButtonMask::NONE);
        assert_eq!(moved.pressure, 0.45);
        let up = pointer_at(&events, 3);
        assert_eq!(up.phase, PointerPhase::Up);
        assert_eq!(up.pointer, PointerId(3));
        assert_eq!(up.position, [51.0, 60.0]);
        assert_eq!(up.delta, [1.0, 0.0]);
        assert_eq!(up.buttons, ButtonMask::NONE);
        let cancel = pointer_at(&events, 4);
        assert_eq!(cancel.phase, PointerPhase::Cancel);
        assert_eq!(cancel.pointer, PointerId(2));
        assert_eq!(cancel.position, [12.0, 14.0]);
        assert_eq!(cancel.delta, [0.0, 0.0]);
        assert_eq!(cancel.device, PointerDevice::Touch);
        let next = pointer_at(&events, 5);
        assert_eq!(next.phase, PointerPhase::Down);
        assert_eq!(next.pointer, PointerId(4));
        assert_eq!(next.position, [20.0, 20.0]);
    }

    #[test]
    fn cancel_all_reports_touches_and_held_buttons_and_releases_capture() {
        let (mut input, events) = recording_state();
        let plain = Modifiers::default();
        input.mouse_down(PointerButton::Left, [1.0, 1.0], plain);
        input.pen_down(PointerButton::Left, [2.0, 2.0], plain, PenAxes::default());
        input.touch_down(TouchKey(1), [3.0, 3.0], plain, 0.3);
        input.cancel_all();
        let events = recorded(&events);
        assert_eq!(events.len(), 9);
        assert_eq!(events[1], RenderInput::Capture { captured: true });
        assert_eq!(pointer_at(&events, 2).phase, PointerPhase::Enter);
        assert_eq!(pointer_at(&events, 2).device, PointerDevice::Pen);
        let touch_cancel = pointer_at(&events, 5);
        assert_eq!(touch_cancel.phase, PointerPhase::Cancel);
        assert_eq!(touch_cancel.device, PointerDevice::Touch);
        assert_eq!(touch_cancel.pointer, PointerId(2));
        assert_eq!(touch_cancel.position, [3.0, 3.0]);
        assert_eq!(touch_cancel.button, None);
        let mouse_cancel = pointer_at(&events, 6);
        assert_eq!(mouse_cancel.phase, PointerPhase::Cancel);
        assert_eq!(mouse_cancel.device, PointerDevice::Mouse);
        assert_eq!(mouse_cancel.pointer, PointerId(0));
        assert_eq!(mouse_cancel.button, Some(PointerButton::Left));
        assert_eq!(mouse_cancel.buttons, ButtonMask::NONE);
        let pen_cancel = pointer_at(&events, 7);
        assert_eq!(pen_cancel.phase, PointerPhase::Cancel);
        assert_eq!(pen_cancel.device, PointerDevice::Pen);
        assert_eq!(pen_cancel.pointer, PointerId(1));
        assert_eq!(pen_cancel.button, Some(PointerButton::Left));
        assert_eq!(pen_cancel.buttons, ButtonMask::NONE);
        assert_eq!(events[8], RenderInput::Capture { captured: false });
    }

    #[test]
    fn cancelling_a_touch_only_contact_does_not_change_capture() {
        let (mut input, events) = recording_state();
        input.touch_down(TouchKey(1), [1.0, 1.0], Modifiers::default(), 0.0);
        input.cancel_all();
        let events = recorded(&events);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[1],
            RenderInput::Pointer(pointer)
                if pointer.phase == PointerPhase::Cancel
                    && pointer.device == PointerDevice::Touch
        ));
    }

    #[test]
    fn mouse_sources_exclude_pen_touchscreen_and_tablet_pads() {
        assert!(is_mouse_source(gdk::InputSource::Mouse));
        assert!(is_mouse_source(gdk::InputSource::Touchpad));
        assert!(is_mouse_source(gdk::InputSource::Trackpoint));
        assert!(!is_mouse_source(gdk::InputSource::Pen));
        assert!(!is_mouse_source(gdk::InputSource::Touchscreen));
        assert!(!is_mouse_source(gdk::InputSource::TabletPad));
        assert!(!is_mouse_source(gdk::InputSource::Keyboard));
    }

    fn pinch_events(events: &[RenderInput]) -> Vec<(GesturePhase, f32, f32)> {
        events
            .iter()
            .filter_map(|event| match event {
                RenderInput::Pinch {
                    phase,
                    magnification,
                    rotation,
                    ..
                } => Some((*phase, *magnification, *rotation)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn pinch_magnification_is_zero_at_no_change_and_signed_for_zoom() {
        let (mut input, events) = recording_state();
        input.gesture_zoom_begin([1.0, 1.0]);
        input.gesture_scale([1.0, 1.0], 1.0);
        input.gesture_scale([1.0, 1.0], 2.0);
        input.gesture_scale([1.0, 1.0], 1.0);
        input.gesture_scale([1.0, 1.0], 0.0);
        input.gesture_zoom_end([1.0, 1.0]);
        let recorded = recorded(&events);
        let pinches = pinch_events(&recorded);
        assert_eq!(pinches[0], (GesturePhase::Begin, 0.0, 0.0));
        assert_eq!(pinches[1], (GesturePhase::Change, 0.0, 0.0));
        assert!(pinches[2].1 > 0.0, "a larger scale zooms in");
        assert!(pinches[3].1 < 0.0, "a smaller scale zooms out");
        assert_eq!(pinches[4].1, 0.0, "an invalid scale reports no change");
        assert_eq!(pinches[5], (GesturePhase::End, 0.0, 0.0));
    }

    #[test]
    fn simultaneous_zoom_and_rotate_share_one_begin_and_end() {
        let (mut input, events) = recording_state();
        input.gesture_zoom_begin([1.0, 2.0]);
        input.gesture_rotate_begin([1.0, 2.0]);
        input.gesture_scale([1.0, 2.0], 1.5);
        input.gesture_rotate([1.0, 2.0], 0.5);
        input.gesture_zoom_end([1.0, 2.0]);
        input.gesture_rotate_end([1.0, 2.0]);
        let pinches = pinch_events(&recorded(&events));
        let phases: Vec<_> = pinches.iter().map(|(phase, _, _)| *phase).collect();
        assert_eq!(
            phases,
            vec![
                GesturePhase::Begin,
                GesturePhase::Change,
                GesturePhase::Change,
                GesturePhase::End,
            ]
        );
        assert!(pinches[1].1 > 0.0);
        assert!(pinches[2].2 > 0.0);
    }

    #[test]
    fn rotate_deltas_wrap_across_plus_or_minus_pi() {
        let (mut input, events) = recording_state();
        input.gesture_rotate_begin([0.0, 0.0]);
        input.gesture_rotate([0.0, 0.0], std::f64::consts::PI);
        input.gesture_rotate([0.0, 0.0], 0.0);
        input.gesture_rotate([0.0, 0.0], 3.0);
        input.gesture_rotate([0.0, 0.0], -3.0);
        input.gesture_rotate_end([0.0, 0.0]);
        let pinches = pinch_events(&recorded(&events));
        // +PI stays +180 degrees; the -PI step wraps to +PI instead of -PI.
        assert!((pinches[1].2 - 180.0).abs() < 1e-3);
        assert!((pinches[2].2 - 180.0).abs() < 1e-3);
        // Crossing the branch cut from 3.0 to -3.0 is a small +delta.
        let expected = (-6.0_f64 + std::f64::consts::TAU).to_degrees() as f32;
        assert!(
            (pinches[4].2 - expected).abs() < 1e-3,
            "wrapped rotation {} != {expected}",
            pinches[4].2
        );
    }
}
