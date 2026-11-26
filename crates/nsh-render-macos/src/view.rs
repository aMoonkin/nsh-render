//! The AppKit view: input forwarding, tracking and window lifecycle.

use std::{cell::RefCell, ptr::NonNull, sync::Arc};

use block2::RcBlock;
use nsh_platform_macos::{
    objc2::{
        AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::{AnyObject, NSObject, ProtocolObject},
    },
    objc2_app_kit::{
        NSEvent, NSEventSubtype, NSResponder, NSTrackingArea, NSTrackingAreaOptions, NSView,
        NSWindow, NSWindowDidBecomeKeyNotification, NSWindowDidResignKeyNotification,
    },
    objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol, NSRect, NSSize},
};
use nsh_render_component::CaptureRequest;
use nsh_render_core::{
    ButtonMask, Key, KeyPhase, PhysicalSize, PointerButton, PointerDevice, PointerId, PointerInput,
    PointerPhase, RenderInput, SceneUpdate, ViewHandle,
};

use crate::clock::ClockControl;
use crate::input;

/// The object-safe subset of [`ViewHandle`] the view's callbacks call.
/// `ViewHandle` requires `Clone`, so it cannot be used behind `dyn`; the
/// view stores this adapter instead.
pub(crate) trait ErasedViewHandle: Send + Sync + 'static {
    fn update(&self, update: SceneUpdate);
    fn set_scale_factor(&self, scale: f32);
    fn resize(&self, size: PhysicalSize);
}

impl<H: ViewHandle> ErasedViewHandle for H {
    fn update(&self, update: SceneUpdate) {
        ViewHandle::update(self, update);
    }

    fn set_scale_factor(&self, scale: f32) {
        ViewHandle::set_scale_factor(self, scale);
    }

    fn resize(&self, size: PhysicalSize) {
        ViewHandle::resize(self, size);
    }
}

#[derive(Default)]
pub(crate) struct NativeRenderViewIvars {
    pub(crate) handle: RefCell<Option<Arc<dyn ErasedViewHandle>>>,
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
            self.send(SceneUpdate::Input(RenderInput::Scroll {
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
            self.send(SceneUpdate::Input(RenderInput::Pinch {
                phase,
                position: self.position(event),
                magnification: event.magnification() as f32,
                // `rotateWithEvent:` is not forwarded yet, so the
                // gesture's rotation is reported as 0.
                rotation: 0.0,
            }));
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
            self.send(SceneUpdate::Input(RenderInput::Key {
                phase,
                key,
                modifiers,
            }));
        }

        #[unsafe(method(keyDown:))]
        fn key_down(&self, event: &NSEvent) {
            // The key is consumed here: text input and IME are
            // deliberately not modelled, so `interpretKeyEvents` is never
            // called and nothing is forwarded to the responder chain.
            let phase = if event.isARepeat() {
                KeyPhase::Repeat
            } else {
                KeyPhase::Down
            };
            self.send(SceneUpdate::Input(RenderInput::Key {
                phase,
                key: input::key(event.keyCode()),
                modifiers: input::modifiers(event.modifierFlags()),
            }));
        }

        #[unsafe(method(keyUp:))]
        fn key_up(&self, event: &NSEvent) {
            self.send(SceneUpdate::Input(RenderInput::Key {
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
);

impl NativeRenderView {
    fn send(&self, update: SceneUpdate) {
        if let Some(handle) = self.ivars().handle.borrow().as_ref() {
            handle.update(update);
        }
    }

    fn position(&self, event: &NSEvent) -> [f32; 2] {
        let point = self.convertPoint_fromView(event.locationInWindow(), None);
        [point.x as f32, point.y as f32]
    }

    /// A button went down: track it, then report the transition and the
    /// capture. The mask of a `Down` includes the button just pressed.
    fn pointer_down(&self, button: PointerButton, event: &NSEvent) {
        {
            let mut held = self.ivars().held_buttons.borrow_mut();
            if !held.contains(&button) {
                held.push(button);
            }
        }
        self.send_pointer(PointerPhase::Down, Some(button), event);
        self.send(SceneUpdate::Input(RenderInput::Capture { captured: true }));
    }

    /// A button came up: stop tracking it (the mask of an `Up` already
    /// excludes the released button), then report the transition and the
    /// capture release.
    fn pointer_up(&self, button: PointerButton, event: &NSEvent) {
        self.ivars()
            .held_buttons
            .borrow_mut()
            .retain(|&held| held != button);
        self.send_pointer(PointerPhase::Up, Some(button), event);
        self.send(SceneUpdate::Input(RenderInput::Capture { captured: false }));
    }

    /// The drag was interrupted (the window resigned key, the view was
    /// hidden or left its window): cancel every held button and release
    /// the capture, so no consumer is stuck mid-gesture.
    fn cancel_held_buttons(&self) {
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
            self.send(SceneUpdate::Input(RenderInput::Pointer(input)));
        }
        self.send(SceneUpdate::Input(RenderInput::Capture { captured: false }));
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
                    view.send(SceneUpdate::Input(RenderInput::Focus { focused: false }));
                } else {
                    view.send(SceneUpdate::Input(RenderInput::Focus { focused: true }));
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
        // Only a tablet event carries real pressure and tilt. A mouse or
        // trackpad event must not report the trackpad's Force Touch
        // pressure as pen pressure, so it stays a mouse with no pressure.
        let (device, pressure, tilt) = if event.subtype() == NSEventSubtype::TabletPoint {
            let tilt = event.tilt();
            (
                PointerDevice::Pen,
                event.pressure(),
                [tilt.x as f32, tilt.y as f32],
            )
        } else {
            (PointerDevice::Mouse, 0.0, [0.0, 0.0])
        };
        self.send(SceneUpdate::Input(RenderInput::Pointer(PointerInput {
            phase,
            position: self.position(event),
            delta: [event.deltaX() as f32, event.deltaY() as f32],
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

pub(crate) fn resize(view: &NativeRenderView) {
    let scale = view
        .window()
        .map_or(1.0, |window| window.backingScaleFactor());
    let bounds = view.bounds().size;
    if let Some(handle) = view.ivars().handle.borrow().as_ref() {
        handle.set_scale_factor(scale as f32);
        handle.resize(PhysicalSize::new(
            (bounds.width * scale).round().max(0.0) as u32,
            (bounds.height * scale).round().max(0.0) as u32,
        ));
    }
}
