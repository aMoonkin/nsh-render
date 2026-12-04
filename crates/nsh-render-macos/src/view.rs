//! The AppKit view: input forwarding, tracking and window lifecycle.

use std::{
    cell::{Cell, RefCell},
    ptr::NonNull,
    sync::Arc,
};

use block2::RcBlock;
use nsh_platform_macos::{
    objc2::{
        AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::{AnyObject, NSObject, ProtocolObject, Sel},
    },
    objc2_app_kit::{
        NSEvent, NSEventSubtype, NSResponder, NSTextInputClient, NSTouch, NSTouchPhase,
        NSTouchType, NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow,
        NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification,
    },
    objc2_foundation::{
        NSArray, NSAttributedString, NSAttributedStringKey, NSNotFound, NSNotification,
        NSNotificationCenter, NSObjectProtocol, NSPoint, NSRange, NSRangePointer, NSRect, NSSize,
        NSString,
    },
};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    ButtonMask, Key, KeyPhase, PhysicalSize, PointerButton, PointerDevice, PointerId, PointerInput,
    PointerPhase, RenderInput, RenderUpdate, SourceView, TextPhase, UpdateSink,
};

use crate::clock::ClockControl;
use crate::input;
use crate::targets::MacTargetPool;

/// One trackpad contact the view is reporting.
#[derive(Debug)]
struct TouchPointer {
    /// AppKit's identity object: stable for a contact's lifetime and
    /// distinct between simultaneous contacts. Kept retained and compared
    /// with `isEqual:`, so two identities that AppKit means as the same
    /// contact match even when they are different objects.
    identity: Retained<AnyObject>,
    pointer: PointerId,
    at: [f32; 2],
}

pub(crate) struct NativeRenderViewIvars {
    /// The source's control channel for this view: size, scale and
    /// visibility flow through it.
    pub(crate) view: RefCell<Option<Arc<dyn SourceView>>>,
    /// The view's update channel, when the source took one: input and
    /// business updates for whatever the attach returned.
    pub(crate) updates: RefCell<Option<UpdateSink>>,
    /// The host-owned target pool, when the presenter exposes one: a
    /// resize must rebuild it before the source hears the new size.
    pub(crate) targets: RefCell<Option<MacTargetPool>>,
    pub(crate) clock: RefCell<Option<Box<dyn ClockControl>>>,
    /// The capture request, taken by the first frame it matches.
    pub(crate) capture: RefCell<Option<CaptureRequest>>,
    /// The pointer buttons currently held, in press order: the source of
    /// the `buttons` mask and of the cancels sent when a drag is
    /// interrupted.
    pub(crate) held_buttons: RefCell<Vec<PointerButton>>,
    /// A weak self-reference, captured by the window-key notification
    /// blocks (set at component creation).
    pub(crate) self_weak: RefCell<Option<Weak<NativeRenderView>>>,
    /// The tokens of the window-key notification observers.
    pub(crate) key_observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
    /// The viewport's render scale: the physical target is
    /// `logical × display_scale × render_scale` and the effective scale the
    /// scene sees folds both in.
    pub(crate) render_scale: Cell<f32>,
    /// The input method's current marked (preedit) text, when composing.
    marked: RefCell<Option<String>>,
    /// The trackpad contacts currently down, keyed by AppKit's identity.
    touches: RefCell<Vec<TouchPointer>>,
    /// The next touch pointer id; 0 is the mouse.
    next_touch_pointer: Cell<u32>,
}

impl Default for NativeRenderViewIvars {
    fn default() -> Self {
        Self {
            view: RefCell::new(None),
            updates: RefCell::new(None),
            targets: RefCell::new(None),
            clock: RefCell::new(None),
            capture: RefCell::new(None),
            held_buttons: RefCell::new(Vec::new()),
            self_weak: RefCell::new(None),
            key_observers: RefCell::new(Vec::new()),
            render_scale: Cell::new(nsh_render_component::control::DEFAULT_RENDER_SCALE),
            marked: RefCell::new(None),
            touches: RefCell::new(Vec::new()),
            next_touch_pointer: Cell::new(1),
        }
    }
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = NativeRenderViewIvars]
    #[name = "NshRenderNativeView"]
    pub(crate) struct NativeRenderView;

    unsafe impl NSObjectProtocol for NativeRenderView {}

    impl NativeRenderView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstResponder))]
        fn accepts_first_responder(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            self.window().map(|window| window.makeFirstResponder(Some(self)));
            self.pointer_down(PointerButton::Left, event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Move, None, event);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.pointer_up(PointerButton::Left, event);
        }

        #[unsafe(method(rightMouseDown:))]
        fn right_mouse_down(&self, event: &NSEvent) {
            self.pointer_down(PointerButton::Right, event);
        }

        #[unsafe(method(rightMouseDragged:))]
        fn right_mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Move, None, event);
        }

        #[unsafe(method(rightMouseUp:))]
        fn right_mouse_up(&self, event: &NSEvent) {
            self.pointer_up(PointerButton::Right, event);
        }

        #[unsafe(method(otherMouseDown:))]
        fn other_mouse_down(&self, event: &NSEvent) {
            self.pointer_down(input::pointer_button(event.buttonNumber()), event);
        }

        #[unsafe(method(otherMouseDragged:))]
        fn other_mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Move, None, event);
        }

        #[unsafe(method(otherMouseUp:))]
        fn other_mouse_up(&self, event: &NSEvent) {
            self.pointer_up(input::pointer_button(event.buttonNumber()), event);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Move, None, event);
        }

        #[unsafe(method(mouseEntered:))]
        fn mouse_entered(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Enter, None, event);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Leave, None, event);
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: forwards AppKit's tracking-area update before
            // replacing the view's own area.
            let _: () = unsafe { msg_send![super(self), updateTrackingAreas] };
            for area in self.trackingAreas().iter() {
                let ours = area.owner().is_some_and(|owner| {
                    std::ptr::eq(
                        &*owner as *const AnyObject as *const (),
                        self as *const Self as *const (),
                    )
                });
                if ours {
                    self.removeTrackingArea(&area);
                }
            }
            let options = NSTrackingAreaOptions::MouseEnteredAndExited
                | NSTrackingAreaOptions::MouseMoved
                | NSTrackingAreaOptions::ActiveInKeyWindow
                | NSTrackingAreaOptions::InVisibleRect;
            // SAFETY: the owner (this view) outlives the tracking area,
            // which the view itself holds. `InVisibleRect` tracks the
            // visible rect, so the rect passed here is unused.
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    NSRect::ZERO,
                    options,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let position = self.position(event);
            self.send(RenderUpdate::Input(RenderInput::Scroll {
                position,
                delta: [event.scrollingDeltaX() as f32, event.scrollingDeltaY() as f32],
                precise: event.hasPreciseScrollingDeltas(),
                modifiers: input::modifiers(event.modifierFlags()),
            }));
        }

        #[unsafe(method(magnifyWithEvent:))]
        fn magnify_with_event(&self, event: &NSEvent) {
            let Some(phase) = input::gesture_phase(event.phase()) else {
                return;
            };
            self.send(RenderUpdate::Input(RenderInput::Pinch {
                phase,
                position: self.position(event),
                magnification: event.magnification() as f32,
                // `rotateWithEvent:` is not forwarded yet, so the
                // gesture's rotation is reported as 0.
                rotation: 0.0,
            }));
        }

        #[unsafe(method(rotateWithEvent:))]
        fn rotate_with_event(&self, event: &NSEvent) {
            let Some(phase) = input::gesture_phase(event.phase()) else {
                return;
            };
            self.send(RenderUpdate::Input(RenderInput::Pinch {
                phase,
                position: self.position(event),
                magnification: 0.0,
                rotation: event.rotation(),
            }));
        }

        #[unsafe(method(touchesBeganWithEvent:))]
        fn touches_began(&self, event: &NSEvent) {
            self.send_touches(PointerPhase::Down, NSTouchPhase::Began, event);
        }

        #[unsafe(method(touchesMovedWithEvent:))]
        fn touches_moved(&self, event: &NSEvent) {
            self.send_touches(PointerPhase::Move, NSTouchPhase::Moved, event);
        }

        #[unsafe(method(touchesEndedWithEvent:))]
        fn touches_ended(&self, event: &NSEvent) {
            self.send_touches(PointerPhase::Up, NSTouchPhase::Ended, event);
        }

        #[unsafe(method(touchesCancelledWithEvent:))]
        fn touches_cancelled(&self, event: &NSEvent) {
            self.send_touches(PointerPhase::Cancel, NSTouchPhase::Cancelled, event);
        }

        #[unsafe(method(flagsChanged:))]
        fn flags_changed(&self, event: &NSEvent) {
            let Some(key) = input::modifier_key(event.keyCode()) else {
                return;
            };
            let modifiers = input::modifiers(event.modifierFlags());
            // A modifier transitions alone: its bit in the event's flags
            // says whether this change was a press or a release.
            let held = match key {
                Key::Shift => modifiers.shift,
                Key::Control => modifiers.control,
                Key::Alt => modifiers.alt,
                Key::Meta => modifiers.meta,
                _ => unreachable!("modifier_key returns only modifier keys"),
            };
            let phase = if held { KeyPhase::Down } else { KeyPhase::Up };
            self.send(RenderUpdate::Input(RenderInput::Key {
                phase,
                key,
                modifiers,
            }));
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            let phase = if event.isARepeat() {
                KeyPhase::Repeat
            } else {
                KeyPhase::Down
            };
            self.send(RenderUpdate::Input(RenderInput::Key {
                phase,
                key: input::key(event.keyCode()),
                modifiers: input::modifiers(event.modifierFlags()),
            }));
            // The key transition above is the portable keymap. Feeding the
            // event to AppKit's text system lets an input method turn it
            // into marked or committed text, which reaches this view as an
            // `NSTextInputClient` callback below.
            let events = NSArray::from_slice(&[event]);
            self.interpretKeyEvents(&events);
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            self.send(RenderUpdate::Input(RenderInput::Key {
                phase: KeyPhase::Up,
                key: input::key(event.keyCode()),
                modifiers: input::modifiers(event.modifierFlags()),
            }));
        }

        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, size: NSSize) {
            // SAFETY: forwards AppKit's setter before publishing the new extent.
            let _: () = unsafe { msg_send![super(self), setFrameSize: size] };
            resize(self);
            // A zero-sized viewport is an invisible one; an extent again is
            // visible.
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.update_visibility();
            }
        }

        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            // SAFETY: forwards AppKit's window transition before reading scale.
            let _: () = unsafe { msg_send![super(self), viewDidMoveToWindow] };
            resize(self);
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.retarget();
            }
            match self.window() {
                Some(window) => self.observe_window_key_status(Some(&window)),
                None => {
                    // No window: no key status to observe and no way to
                    // finish a drag (this is not a focus change, so no
                    // `Focus` event goes with the cancels).
                    self.observe_window_key_status(None);
                    self.cancel_held_buttons();
                }
            }
        }

        #[unsafe(method(viewDidMoveToSuperview))]
        fn view_did_move_to_superview(&self) {
            // SAFETY: forwards AppKit's superview transition.
            let _: () = unsafe { msg_send![super(self), viewDidMoveToSuperview] };
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.retarget();
            }
        }

        #[unsafe(method(setHidden:))]
        fn set_hidden(&self, hidden: bool) {
            // SAFETY: forwards AppKit's setter before reading the new state.
            let _: () = unsafe { msg_send![super(self), setHidden: hidden] };
            if hidden {
                // A hidden view cannot finish a drag: cancel it. The
                // window may still be key, so no `Focus` event goes with
                // the cancels.
                self.cancel_held_buttons();
            }
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.update_visibility();
            }
        }
    }

    // SAFETY: every required selector has the protocol's signature. The view
    // keeps no document; it reports an input method's marked text and the
    // text it commits, so the application can draw its own editor.
    unsafe impl NSTextInputClient for NativeRenderView {
        #[unsafe(method(insertText:replacementRange:))]
        unsafe fn insert_text(&self, string: &AnyObject, _replacement: NSRange) {
            let text = marked_text(string).unwrap_or_default();
            self.ivars().marked.replace(None);
            if !text.is_empty() {
                self.send(RenderUpdate::Input(RenderInput::Text {
                    text,
                    composition: TextPhase::Commit,
                }));
            }
        }

        #[unsafe(method(doCommandBySelector:))]
        unsafe fn do_command(&self, _selector: Sel) {}

        #[unsafe(method(setMarkedText:selectedRange:replacementRange:))]
        unsafe fn set_marked_text(
            &self,
            string: &AnyObject,
            selection: NSRange,
            _replacement: NSRange,
        ) {
            let text = marked_text(string).unwrap_or_default();
            if text.is_empty() {
                // An empty marked text clears the composition: AppKit sends
                // it when the input method abandons the preedit. Keeping an
                // empty `Some` would report a composition that is not there.
                self.ivars().marked.replace(None);
                self.send(RenderUpdate::Input(RenderInput::Text {
                    text,
                    composition: TextPhase::Cancel,
                }));
                return;
            }
            // `NSNotFound` says the input method has no cursor in the text;
            // there is no position to report, never a fabricated one.
            let cursor = (selection.location != NSNotFound as usize)
                .then(|| input::char_index(&text, selection.location));
            let update = RenderUpdate::Input(RenderInput::Text {
                text: text.clone(),
                composition: TextPhase::Preedit { cursor },
            });
            self.ivars().marked.replace(Some(text));
            self.send(update);
        }

        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {
            let Some(text) = self.ivars().marked.replace(None) else {
                return;
            };
            self.send(RenderUpdate::Input(RenderInput::Text {
                text,
                composition: TextPhase::Cancel,
            }));
        }

        #[unsafe(method(selectedRange))]
        fn selected_range(&self) -> NSRange {
            // The view owns no document the framework could locate a
            // selection in; the application draws any editor itself.
            NSRange::new(0, 0)
        }

        #[unsafe(method(markedRange))]
        fn marked_range(&self) -> NSRange {
            marked_range(self)
        }

        #[unsafe(method(hasMarkedText))]
        fn has_marked_text(&self) -> bool {
            self.ivars().marked.borrow().is_some()
        }

        // A retained return belongs to the `id` family, which routes it
        // through the macro's retained-return conversion.
        #[unsafe(method_id(attributedSubstringForProposedRange:actualRange:))]
        unsafe fn attributed_substring(
            &self,
            _range: NSRange,
            _actual_range: NSRangePointer,
        ) -> Option<Retained<NSAttributedString>> {
            None
        }

        #[unsafe(method_id(validAttributesForMarkedText))]
        fn valid_attributes(&self) -> Retained<NSArray<NSAttributedStringKey>> {
            NSArray::new()
        }

        #[unsafe(method(firstRectForCharacterRange:actualRange:))]
        unsafe fn first_rect(
            &self,
            _range: NSRange,
            _actual_range: NSRangePointer,
        ) -> NSRect {
            // The candidate window sits at the viewport, in screen
            // coordinates: the view has no text the framework could
            // locate, so its bounds stand in for the character's rect.
            let bounds = self.convertRect_toView(self.bounds(), None);
            match self.window() {
                Some(window) => window.convertRectToScreen(bounds),
                None => bounds,
            }
        }

        #[unsafe(method(characterIndexForPoint:))]
        fn character_index(&self, _point: NSPoint) -> usize {
            0
        }
    }
);

impl NativeRenderView {
    fn send(&self, update: RenderUpdate) {
        if let Some(updates) = self.ivars().updates.borrow().as_ref() {
            updates(update);
        }
    }

    /// Reports the contacts AppKit says changed in `event`, each as its own
    /// touch pointer. A contact keeps its `PointerId` for the whole gesture:
    /// two fingers moving at once never share an id, so a consumer can orbit
    /// and pan independently.
    fn send_touches(&self, phase: PointerPhase, matching: NSTouchPhase, event: &NSEvent) {
        let touches = event.touchesMatchingPhase_inView(matching, Some(self));
        let modifiers = input::modifiers(event.modifierFlags());
        self.report_touches(phase, touches.iter(), modifiers);
    }

    fn report_touches(
        &self,
        phase: PointerPhase,
        touches: impl Iterator<Item = Retained<NSTouch>>,
        modifiers: nsh_render_core::Modifiers,
    ) {
        for touch in touches {
            let identity = touch.identity();
            // A direct touch (a touchscreen) reports its location in the
            // view. An indirect one (a trackpad) raises
            // `NSInternalInconsistencyException` from `locationInView:`, so
            // its normalized position is scaled into the view instead.
            let kind = touch.r#type();
            let position = if kind == NSTouchType::Direct {
                let point = touch.locationInView(Some(self));
                [point.x as f32, point.y as f32]
            } else {
                let point = indirect_position(touch.normalizedPosition(), self.bounds());
                [point.x as f32, point.y as f32]
            };
            let (pointer, delta) = {
                let mut pointers = self.ivars().touches.borrow_mut();
                match pointers
                    .iter_mut()
                    .find(|entry| same_identity(&entry.identity, &identity))
                {
                    Some(entry) => {
                        let delta = [position[0] - entry.at[0], position[1] - entry.at[1]];
                        entry.at = position;
                        (entry.pointer, delta)
                    }
                    None if matches!(phase, PointerPhase::Up | PointerPhase::Cancel) => {
                        // A contact this view never saw begin: the gesture
                        // was cancelled and its entries drained already.
                        // Allocating a new id would report an end for a
                        // press no consumer ever saw.
                        continue;
                    }
                    None => {
                        let pointer = PointerId(self.ivars().next_touch_pointer.get());
                        self.ivars()
                            .next_touch_pointer
                            .set(pointer.0.saturating_add(1));
                        pointers.push(TouchPointer {
                            identity: identity.clone(),
                            pointer,
                            at: position,
                        });
                        (pointer, [0.0; 2])
                    }
                }
            };
            let mut input = PointerInput::new(phase, position);
            input.delta = delta;
            input.modifiers = modifiers;
            input.pointer = pointer;
            input.device = PointerDevice::Touch;
            self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
            if matches!(phase, PointerPhase::Up | PointerPhase::Cancel) {
                self.ivars()
                    .touches
                    .borrow_mut()
                    .retain(|entry| !same_identity(&entry.identity, &identity));
            }
        }
    }

    /// Ends every touch gesture (the window lost key status, the view was
    /// hidden or left its window).
    fn cancel_touches(&self) {
        let touches = std::mem::take(&mut *self.ivars().touches.borrow_mut());
        for touch in touches {
            let mut input = PointerInput::new(PointerPhase::Cancel, touch.at);
            input.pointer = touch.pointer;
            input.device = PointerDevice::Touch;
            self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
        }
    }

    fn position(&self, event: &NSEvent) -> [f32; 2] {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        [point.x as f32, point.y as f32]
    }

    /// A button went down: track it, then report the transition. The
    /// capture is reported only when the first button of a gesture goes
    /// down; a second button of a chord keeps the capture it already has.
    fn pointer_down(&self, button: PointerButton, event: &NSEvent) {
        let was_empty = {
            let mut held = self.ivars().held_buttons.borrow_mut();
            let was_empty = held.is_empty();
            if !held.contains(&button) {
                held.push(button);
            }
            was_empty
        };
        self.send_pointer(PointerPhase::Down, Some(button), event);
        if was_empty {
            self.send(RenderUpdate::Input(RenderInput::Capture { captured: true }));
        }
    }

    /// A button came up: stop tracking it (the mask of an `Up` already
    /// excludes the released button), then report the transition. The
    /// capture is released only when the last held button came up.
    fn pointer_up(&self, button: PointerButton, event: &NSEvent) {
        let released_last = {
            let mut held = self.ivars().held_buttons.borrow_mut();
            let was_held = !held.is_empty();
            held.retain(|&held| held != button);
            was_held && held.is_empty()
        };
        self.send_pointer(PointerPhase::Up, Some(button), event);
        if released_last {
            self.send(RenderUpdate::Input(RenderInput::Capture {
                captured: false,
            }));
        }
    }

    /// The drag was interrupted (the window resigned key, the view was
    /// hidden or left its window): cancel every held button and release
    /// the capture, so no consumer is stuck mid-gesture.
    fn cancel_held_buttons(&self) {
        // Touch contacts have no buttons but still owe their consumers a
        // cancel.
        self.cancel_touches();
        let held = std::mem::take(&mut *self.ivars().held_buttons.borrow_mut());
        if held.is_empty() {
            return;
        }
        for button in held {
            // The platform cancelled the drag: no position or delta is
            // meaningful, nothing is held any more, and the button field
            // says which press is undone.
            let mut input = PointerInput::new(PointerPhase::Cancel, [0.0, 0.0]);
            input.button = Some(button);
            self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
        }
        self.send(RenderUpdate::Input(RenderInput::Capture {
            captured: false,
        }));
    }

    /// Observes the key-status transitions of `window`, replacing any
    /// previous window's observation. A resign cancels the drag and
    /// reports the focus loss; a become reports the focus gain. With
    /// `None` the previous observation is only removed.
    pub(crate) fn observe_window_key_status(&self, window: Option<&NSWindow>) {
        let center = NSNotificationCenter::defaultCenter();
        let mut observers = self.ivars().key_observers.borrow_mut();
        for observer in observers.drain(..) {
            // SAFETY: an observer token of the default center.
            unsafe { center.removeObserver(observer.as_ref()) };
        }
        let (Some(window), Some(weak)) = (window, self.ivars().self_weak.borrow().clone()) else {
            return;
        };
        // SAFETY: immutable AppKit notification-name constants.
        for (name, resigned) in unsafe {
            [
                (NSWindowDidBecomeKeyNotification, false),
                (NSWindowDidResignKeyNotification, true),
            ]
        } {
            let weak = weak.clone();
            let block = RcBlock::new(move |_: NonNull<NSNotification>| {
                let Some(view) = weak.load() else {
                    return;
                };
                if resigned {
                    view.cancel_held_buttons();
                    view.send(RenderUpdate::Input(RenderInput::Focus { focused: false }));
                } else {
                    view.send(RenderUpdate::Input(RenderInput::Focus { focused: true }));
                }
            });
            // SAFETY: AppKit posts window notifications on the main
            // thread, where the block runs; the token is removed when the
            // view leaves the window or the component drops.
            observers.push(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    Some(window),
                    None,
                    &block,
                )
            });
        }
    }

    fn send_pointer(&self, phase: PointerPhase, button: Option<PointerButton>, event: &NSEvent) {
        let mut buttons = ButtonMask::NONE;
        for &held in self.ivars().held_buttons.borrow().iter() {
            buttons.insert(held);
        }
        // Only a tablet event carries real pressure and tilt, and only a
        // move or a button transition carries a delta or a subtype:
        // `mouseEntered:`/`mouseExited:` raise
        // `NSInternalInconsistencyException` for those accessors, so their
        // event is never asked.
        let (tablet, event_delta, event_pressure, event_tilt) =
            if matches!(phase, PointerPhase::Enter | PointerPhase::Leave) {
                (false, [0.0; 2], 0.0, [0.0; 2])
            } else {
                let tablet = event.subtype() == NSEventSubtype::TabletPoint;
                if tablet {
                    let tilt = event.tilt();
                    (
                        true,
                        [event.deltaX() as f32, event.deltaY() as f32],
                        event.pressure(),
                        [tilt.x as f32, tilt.y as f32],
                    )
                } else {
                    (
                        false,
                        [event.deltaX() as f32, event.deltaY() as f32],
                        0.0,
                        [0.0, 0.0],
                    )
                }
            };
        let (delta, device, pressure, tilt) =
            pointer_metrics(phase, tablet, event_delta, event_pressure, event_tilt);
        self.send(RenderUpdate::Input(RenderInput::Pointer(PointerInput {
            phase,
            position: self.position(event),
            delta,
            button,
            buttons,
            modifiers: input::modifiers(event.modifierFlags()),
            // Touch and tablet proximity are follow-up work.
            pointer: PointerId(0),
            device,
            pressure,
            tilt,
        })));
    }
}

/// The point an indirect (trackpad) touch reports, scaled into `bounds`.
///
/// A trackpad's `normalizedPosition` runs from its bottom left; the view is
/// flipped, so the vertical axis grows downward from the top.
fn indirect_position(normalized: NSPoint, bounds: NSRect) -> NSPoint {
    NSPoint::new(
        bounds.origin.x + normalized.x * bounds.size.width,
        bounds.origin.y + (1.0 - normalized.y) * bounds.size.height,
    )
}

/// Whether two AppKit touch identities name the same contact, by
/// Objective-C equality rather than object address.
fn same_identity(left: &AnyObject, right: &AnyObject) -> bool {
    // SAFETY: `isEqual:` is NSObject's method and both values are objects.
    unsafe { msg_send![left, isEqual: right] }
}

/// The delta, device, pressure and tilt a pointer transition carries.
///
/// Enter and leave carry none of them: AppKit raises for those accessors on
/// a tracking-area event, and such an event is never a tablet point.
fn pointer_metrics(
    phase: PointerPhase,
    tablet: bool,
    event_delta: [f32; 2],
    event_pressure: f32,
    event_tilt: [f32; 2],
) -> ([f32; 2], PointerDevice, f32, [f32; 2]) {
    if matches!(phase, PointerPhase::Enter | PointerPhase::Leave) {
        return ([0.0; 2], PointerDevice::Mouse, 0.0, [0.0; 2]);
    }
    if tablet {
        (event_delta, PointerDevice::Pen, event_pressure, event_tilt)
    } else {
        // A mouse or trackpad event must not report the trackpad's Force
        // Touch pressure as pen pressure.
        (event_delta, PointerDevice::Mouse, 0.0, [0.0; 2])
    }
}

/// The range AppKit should consider marked: the preedit's UTF-16 length,
/// or `NSNotFound` when nothing is composing.
fn marked_range(view: &NativeRenderView) -> NSRange {
    match view.ivars().marked.borrow().as_deref() {
        Some(text) => NSRange::new(0, text.encode_utf16().count()),
        None => NSRange::new(isize::MAX as usize, 0),
    }
}

/// The string an input-method callback carries: a plain string, or the
/// string of an attributed one.
fn marked_text(string: &AnyObject) -> Option<String> {
    if let Some(text) = string.downcast_ref::<NSString>() {
        return Some(text.to_string());
    }
    string
        .downcast_ref::<NSAttributedString>()
        .map(|text| text.string().to_string())
}

/// The view's physical extent and effective scale, as the renderer hears
/// them: `logical × display_scale × render_scale` and
/// `display_scale × render_scale` respectively.
pub(crate) fn extent(view: &NativeRenderView) -> (PhysicalSize, f32) {
    let display_scale = view
        .window()
        .map_or(1.0, |window| window.backingScaleFactor());
    let render_scale = view.ivars().render_scale.get();
    let bounds = view.bounds().size;
    (
        nsh_render_component::control::physical_size(
            bounds.width,
            bounds.height,
            display_scale,
            render_scale,
        ),
        nsh_render_component::control::effective_scale(display_scale, render_scale),
    )
}

pub(crate) fn resize(view: &NativeRenderView) {
    let (size, scale) = extent(view);
    // The pool moves first: a source that calls `targets.description()` or
    // `targets.acquire()` from its own `resize` must already see the new
    // extent and the bumped pool generation.
    if let Some(targets) = view.ivars().targets.borrow().as_ref() {
        targets.resize(size);
    }
    if let Some(target) = view.ivars().view.borrow().as_ref() {
        target.set_scale_factor(scale);
        target.set_render_scale(view.ivars().render_scale.get());
        target.resize(size);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_indirect_touch_scales_into_the_flipped_view() {
        let bounds = NSRect::new(NSPoint::new(10.0, 20.0), NSSize::new(200.0, 100.0));
        let point = indirect_position(NSPoint::new(0.25, 0.75), bounds);
        assert_eq!(point.x, 60.0);
        // The trackpad's bottom left is the view's bottom, which in a
        // flipped view is the larger y.
        assert_eq!(point.y, 45.0);

        let top_left = indirect_position(NSPoint::new(0.0, 1.0), bounds);
        assert_eq!((top_left.x, top_left.y), (10.0, 20.0));
        let bottom_right = indirect_position(NSPoint::new(1.0, 0.0), bounds);
        assert_eq!((bottom_right.x, bottom_right.y), (210.0, 120.0));
    }

    #[test]
    fn touch_identities_compare_by_object_equality_not_address() {
        // Mutable strings are heap-allocated, so two of them are distinct
        // objects even when their contents match (an `NSString` of the same
        // short content can be a tagged pointer shared by both).
        use nsh_platform_macos::objc2_foundation::NSMutableString;

        let first = NSMutableString::from_str("contact");
        let second = NSMutableString::from_str("contact");
        let first: Retained<AnyObject> = first.into_super().into_super().into_super();
        let second: Retained<AnyObject> = second.into_super().into_super().into_super();
        assert_ne!(
            Retained::as_ptr(&first),
            Retained::as_ptr(&second),
            "the two identities are distinct objects"
        );
        assert!(
            same_identity(&first, &second),
            "equal identities name the same contact"
        );

        let other: Retained<AnyObject> = NSMutableString::from_str("another contact")
            .into_super()
            .into_super()
            .into_super();
        assert!(!same_identity(&first, &other));
    }

    #[test]
    fn enter_and_leave_carry_no_delta_device_or_pressure() {
        for phase in [PointerPhase::Enter, PointerPhase::Leave] {
            let metrics = pointer_metrics(phase, true, [9.0, 8.0], 0.7, [0.3, -0.4]);
            assert_eq!(
                metrics,
                ([0.0, 0.0], PointerDevice::Mouse, 0.0, [0.0, 0.0]),
                "{phase:?} reports no event accessor at all"
            );
        }
    }

    #[test]
    fn a_tablet_point_carries_pen_pressure_and_tilt() {
        assert_eq!(
            pointer_metrics(PointerPhase::Move, true, [3.0, 4.0], 0.7, [0.3, -0.4]),
            ([3.0, 4.0], PointerDevice::Pen, 0.7, [0.3, -0.4])
        );
        // A move on a non-tablet device stays a mouse with no pressure.
        assert_eq!(
            pointer_metrics(PointerPhase::Move, false, [3.0, 4.0], 0.7, [0.3, -0.4]),
            ([3.0, 4.0], PointerDevice::Mouse, 0.0, [0.0, 0.0])
        );
    }
}
