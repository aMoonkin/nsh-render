//! GTK input events mapped to the contract's device-neutral input.
//!
//! Pointer, touch, pen, scroll, key and focus input arrive through GTK 4
//! event controllers attached to the render widget — the NshView's
//! capture-phase handler lets press, motion and touch events through to a
//! hosted native widget. Positions are widget-relative logical points.
//!
//! Mouse events use `GestureClick` and `EventControllerMotion`, which keep
//! the pointer grab while a button is held. Pen and touchscreen events are
//! read from the GDK events through an `EventControllerLegacy` in the
//! capture phase: a pen reports tool events with pressure and tilt axes, and
//! a touchscreen reports one pointer per active touch sequence. Pointer ids
//! follow the contract: the mouse is `PointerId(0)`, the pen `PointerId(1)`
//! and touch contacts take ids from 2.

use std::cell::RefCell;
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
    ButtonMask, Key, KeyPhase, Modifiers, PointerButton, PointerDevice, PointerId, PointerInput,
    PointerPhase, RenderInput, RenderUpdate, TextPhase, UpdateSink,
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
        let delta = self.mouse.advance(position);
        let sample = Self::mouse_sample(PointerPhase::Enter, position, delta, None, modifiers);
        self.send_pointer(&self.mouse, sample);
    }

    /// Drops the mouse's last position (the pointer left the widget).
    fn pointer_left(&mut self) {
        if let Some(position) = self.mouse.leave() {
            let input = PointerInput::new(PointerPhase::Leave, position);
            self.send(RenderInput::Pointer(input));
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
            let sample = PointerSample {
                phase: PointerPhase::Cancel,
                position: [0.0; 2],
                delta: [0.0; 2],
                button: Some(button),
                modifiers: Modifiers::default(),
                pressure: 0.0,
                tilt: [0.0; 2],
            };
            let track = if pen { &self.pen } else { &self.mouse };
            self.send_pointer(track, sample);
        }
        self.update_capture();
    }

    /// Cancels every held button and touch contact and releases the pointer
    /// capture: used when the widget is hidden, leaves the window, or loses
    /// focus.
    pub(crate) fn cancel_all(&mut self) {
        self.cancel_touches();
        self.cancel_buttons(false);
        self.cancel_buttons(true);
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
}

/// Attaches the controllers to `widget` and returns the input handle so the
/// host can cancel held buttons and compositions on visibility or focus loss.
pub(crate) fn attach(widget: &RenderWidget, updates: Option<UpdateSink>) -> InputHandle {
    let state = Rc::new(RefCell::new(InputState::new(updates)));

    // Pen and touchscreen events: GDK reports pen tool events as button
    // and motion events tagged with the pen device and tool, and each touch
    // contact as its own touch event sequence. Reading them from a legacy
    // controller in the capture phase gives every contact its own pointer
    // and leaves the mouse gestures their pointer grab. The mouse events
    // the legacy controller also sees are ignored here.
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

    // Mouse buttons.
    let click = gtk::GestureClick::new();
    click.set_button(0);
    click.connect_pressed({
        let state = state.clone();
        let widget = widget.downgrade();
        move |gesture, _n_press, x, y| {
            if !mouse_controller_event(gesture) {
                return;
            }
            let position = [x as f32, y as f32];
            let button = pointer_button(gesture.current_button());
            let modifiers = modifiers_from_state(gesture.current_event_state());
            state.borrow_mut().mouse_down(button, position, modifiers);
            if let Some(widget) = widget.upgrade() {
                let _ = widget.grab_focus();
            }
        }
    });
    click.connect_released({
        let state = state.clone();
        move |gesture, _n_press, x, y| {
            if !mouse_controller_event(gesture) {
                return;
            }
            let position = [x as f32, y as f32];
            let button = pointer_button(gesture.current_button());
            let modifiers = modifiers_from_state(gesture.current_event_state());
            state.borrow_mut().mouse_up(button, position, modifiers);
        }
    });
    click.connect_cancel({
        let state = state.clone();
        move |gesture, _sequence| {
            if !mouse_controller_event(gesture) {
                return;
            }
            state.borrow_mut().cancel_buttons(false);
        }
    });
    widget.add_controller(click);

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
            if !mouse_controller_event(controller) {
                return;
            }
            state.borrow_mut().pointer_left();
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

/// Handles the pen and touchscreen events read from the legacy controller.
/// Mouse events are left to the gesture and motion controllers; emulated
/// pointer events from a touchscreen are ignored so a touch is reported
/// once, as a touch contact.
fn pointer_event(widget: &RenderWidget, state: &Rc<RefCell<InputState>>, event: &gdk::Event) {
    use gdk::EventType as T;
    if event.is_pointer_emulated() {
        return;
    }
    match event.event_type() {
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
            state.borrow_mut().pen_leave(modifiers);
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
    controller.current_event_device().is_none_or(|device| {
        is_mouse_source(device.source())
            && !device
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
        input.pointer_left();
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
}
