//! The UIKit render view: touch, gesture, keyboard and lifecycle input.
//!
//! The view is the native component's visible surface: its backing layer's
//! `contents` is the presented IOSurface. It accepts multiple touches,
//! forwards direct touches and the Apple Pencil (with pressure and tilt)
//! as pointer input, turns the pinch recognizer into [`RenderInput::Pinch`]
//! and an indirect-scroll-only pan recognizer into [`RenderInput::Scroll`],
//! and delivers hardware keyboard presses through the portable keymap.
//!
//! Geometry and visibility follow UIKit's lifecycle: layout, window and
//! superview changes and trait-collection changes recompute the physical
//! extent and display scale, update the layer's `contentsScale`, notify the
//! source and re-check the viewport's visibility.

use std::{
    cell::{Cell, RefCell},
    sync::Arc,
};

use nsh_render_core::{
    GesturePhase, Key, KeyPhase, PhysicalSize, PointerDevice, PointerId, PointerInput,
    PointerPhase, RenderInput, RenderUpdate, SourceView, UpdateSink,
};
use objc2::{
    DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::{Allocated, Retained},
    runtime::NSObject,
    sel,
};
use objc2_core_foundation::CGRect;
use objc2_foundation::{NSArray, NSNumber, NSSet};
use objc2_quartz_core::kCAGravityResize;
use objc2_ui_kit::{
    UIEvent, UIGestureRecognizerState, UIHoverGestureRecognizer, UIKey, UIPanGestureRecognizer,
    UIPinchGestureRecognizer, UIPress, UIPressesEvent, UIResponder, UIScrollTypeMask, UITouch,
    UITouchType, UITraitCollection, UITraitEnvironment, UIView,
};

use crate::clock::ClockControl;
use crate::input;

/// The host-owned target pool the view's resize path rebuilds before the
/// source hears the new extent.
pub(crate) use nsh_render_apple::targets::AppleTargetPool;

pub(crate) struct NativeRenderViewIvars {
    /// The source's control channel for this view: size, scale and
    /// visibility flow through it.
    pub(crate) view: RefCell<Option<Arc<dyn SourceView>>>,
    /// The view's update channel, when the source took one: input and
    /// business updates for whatever the attach returned.
    pub(crate) updates: RefCell<Option<UpdateSink>>,
    /// The host-owned target pool: a resize must rebuild it before the
    /// source hears the new size.
    pub(crate) targets: RefCell<Option<AppleTargetPool>>,
    pub(crate) clock: RefCell<Option<Box<dyn ClockControl>>>,
    /// The capture request, taken by the first frame it matches.
    pub(crate) capture: RefCell<Option<nsh_render_component::CaptureRequest>>,
    /// The viewport's render scale: the physical target is
    /// `logical × display_scale × render_scale` and the effective scale the
    /// scene sees folds both in.
    pub(crate) render_scale: Cell<f32>,
    /// The extent and effective scale last announced to the source (and
    /// built the target pool at).
    pub(crate) last_extent: Cell<Option<(PhysicalSize, f32)>>,
    /// Whether this view can take keyboard focus (`canBecomeFirstResponder`).
    focusable: Cell<bool>,
    /// Whether this view is currently the first responder.
    focused: Cell<bool>,
    /// The active touch contacts, keyed by their UIKit object address.
    pointers: RefCell<input::PointerTracker>,
    /// The hover pointer's last logical position.
    hover_at: Cell<Option<[f32; 2]>>,
    /// The pinch recognizer's previous cumulative scale.
    pinch_scale: Cell<f64>,
    /// The scroll pan's translation baseline, for incremental deltas.
    scroll_translation: Cell<[f64; 2]>,
    /// The attached gesture recognizers, retained so `detach` can remove
    /// them and their targets.
    pinch: RefCell<Option<Retained<UIPinchGestureRecognizer>>>,
    hover: RefCell<Option<Retained<UIHoverGestureRecognizer>>>,
    pan: RefCell<Option<Retained<UIPanGestureRecognizer>>>,
}

impl Default for NativeRenderViewIvars {
    fn default() -> Self {
        Self {
            view: RefCell::new(None),
            updates: RefCell::new(None),
            targets: RefCell::new(None),
            clock: RefCell::new(None),
            capture: RefCell::new(None),
            render_scale: Cell::new(nsh_render_component::control::DEFAULT_RENDER_SCALE),
            last_extent: Cell::new(None),
            focusable: Cell::new(true),
            focused: Cell::new(false),
            pointers: RefCell::new(input::PointerTracker::new()),
            hover_at: Cell::new(None),
            pinch_scale: Cell::new(1.0),
            scroll_translation: Cell::new([0.0; 2]),
            pinch: RefCell::new(None),
            hover: RefCell::new(None),
            pan: RefCell::new(None),
        }
    }
}

define_class!(
    /// The UIKit view that presents a render source's frames and routes input.
    #[unsafe(super(UIView, UIResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = NativeRenderViewIvars]
    #[name = "NshRenderIosView"]
    pub(crate) struct NativeRenderView;

    impl NativeRenderView {
        #[unsafe(method_id(initWithFrame:))]
        fn init_with_frame(this: Allocated<Self>, frame: CGRect) -> Retained<Self> {
            let this = this.set_ivars(NativeRenderViewIvars::default());
            // SAFETY: UIView's designated initializer.
            let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
            view.setMultipleTouchEnabled(true);
            view.setUserInteractionEnabled(true);
            let layer = view.layer();
            // SAFETY: an immutable Core Animation constant.
            layer.setContentsGravity(unsafe { kCAGravityResize });
            layer.setOpaque(true);
            view.install_gestures();
            view
        }

        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };
            resize(self);
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.update_visibility();
            }
        }

        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window(&self) {
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), didMoveToWindow] };
            resize(self);
            if self.window().is_none() {
                self.cancel_active_pointers();
            }
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.retarget();
            }
        }

        #[unsafe(method(didMoveToSuperview))]
        fn did_move_to_superview(&self) {
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), didMoveToSuperview] };
            resize(self);
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.retarget();
            }
        }

        #[unsafe(method(setHidden:))]
        fn set_hidden(&self, hidden: bool) {
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), setHidden: hidden] };
            if hidden {
                self.cancel_active_pointers();
            }
            resize(self);
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.update_visibility();
            }
        }

        #[unsafe(method(traitCollectionDidChange:))]
        fn trait_collection_did_change(&self, previous: Option<&UITraitCollection>) {
            // SAFETY: calling the superclass implementation.
            let _: () = unsafe { msg_send![super(self), traitCollectionDidChange: previous] };
            resize(self);
            if let Some(clock) = self.ivars().clock.borrow().as_ref() {
                clock.update_visibility();
            }
        }

        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            if self.ivars().focusable.get() && !self.isFirstResponder() {
                let _ = self.becomeFirstResponder();
            }
            self.report_touches(PointerPhase::Down, touches);
        }

        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.report_touches(PointerPhase::Move, touches);
        }

        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.report_touches(PointerPhase::Up, touches);
        }

        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, _event: Option<&UIEvent>) {
            self.report_touches(PointerPhase::Cancel, touches);
        }

        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder(&self) -> bool {
            self.ivars().focusable.get()
        }

        #[unsafe(method(becomeFirstResponder))]
        fn become_first_responder(&self) -> bool {
            // SAFETY: calling the superclass implementation.
            let accepted: bool = unsafe { msg_send![super(self), becomeFirstResponder] };
            if accepted && !self.ivars().focused.replace(true) {
                self.send(RenderUpdate::Input(RenderInput::Focus { focused: true }));
            }
            accepted
        }

        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            // SAFETY: calling the superclass implementation.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned && self.ivars().focused.replace(false) {
                self.send(RenderUpdate::Input(RenderInput::Focus {
                    focused: false,
                }));
            }
            resigned
        }

        #[unsafe(method(pressesBegan:withEvent:))]
        fn presses_began(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.report_presses(presses, KeyPhase::Down) {
                // SAFETY: calling the superclass implementation.
                let _: () = unsafe {
                    msg_send![super(self), pressesBegan: presses, withEvent: event]
                };
            }
        }

        #[unsafe(method(pressesEnded:withEvent:))]
        fn presses_ended(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.report_presses(presses, KeyPhase::Up) {
                // SAFETY: calling the superclass implementation.
                let _: () = unsafe {
                    msg_send![super(self), pressesEnded: presses, withEvent: event]
                };
            }
        }

        #[unsafe(method(pressesCancelled:withEvent:))]
        fn presses_cancelled(&self, presses: &NSSet<UIPress>, event: Option<&UIPressesEvent>) {
            if !self.report_presses(presses, KeyPhase::Up) {
                // SAFETY: calling the superclass implementation.
                let _: () = unsafe {
                    msg_send![super(self), pressesCancelled: presses, withEvent: event]
                };
            }
        }

        #[unsafe(method(handlePinch:))]
        fn handle_pinch(&self, recognizer: &UIPinchGestureRecognizer) {
            self.pinch_event(recognizer);
        }

        #[unsafe(method(handleHover:))]
        fn handle_hover(&self, recognizer: &UIHoverGestureRecognizer) {
            self.hover_event(recognizer);
        }

        #[unsafe(method(handleScrollPan:))]
        fn handle_scroll_pan(&self, recognizer: &UIPanGestureRecognizer) {
            self.scroll_pan_event(recognizer);
        }
    }
);

impl NativeRenderView {
    fn send(&self, update: RenderUpdate) {
        if let Some(updates) = self.ivars().updates.borrow().as_ref() {
            updates(update);
        }
    }

    /// Installs the gesture recognizers: pinch, pointer hover and an
    /// indirect-scroll-only pan.
    ///
    /// The pan recognizer accepts no touch types, so only indirect scroll
    /// events (a mouse wheel or trackpad scroll) drive it: direct touches and
    /// the Apple Pencil are never claimed and keep flowing to the touch
    /// callbacks above. The pinch recognizer does not cancel touches in the
    /// view, so a two-finger touch stream and the pinch stream coexist, as
    /// they do on the other hosts.
    fn install_gestures(&self) {
        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        // SAFETY: `self` implements `handlePinch:` and outlives the
        // recognizer, which the view retains and `detach` removes.
        let pinch = unsafe {
            UIPinchGestureRecognizer::initWithTarget_action(
                UIPinchGestureRecognizer::alloc(mtm),
                Some(self),
                Some(sel!(handlePinch:)),
            )
        };
        pinch.setCancelsTouchesInView(false);
        self.addGestureRecognizer(&pinch);
        self.ivars().pinch.replace(Some(pinch));

        // SAFETY: `self` implements `handleHover:` and outlives the
        // recognizer, which the view retains and `detach` removes.
        let hover = unsafe {
            UIHoverGestureRecognizer::initWithTarget_action(
                UIHoverGestureRecognizer::alloc(mtm),
                Some(self),
                Some(sel!(handleHover:)),
            )
        };
        hover.setCancelsTouchesInView(false);
        self.addGestureRecognizer(&hover);
        self.ivars().hover.replace(Some(hover));

        // SAFETY: `self` implements `handleScrollPan:` and outlives the
        // recognizer, which the view retains and `detach` removes.
        let pan = unsafe {
            UIPanGestureRecognizer::initWithTarget_action(
                UIPanGestureRecognizer::alloc(mtm),
                Some(self),
                Some(sel!(handleScrollPan:)),
            )
        };
        // Scroll-only: no touch types means neither direct touches nor the
        // Apple Pencil can begin this pan; only indirect scroll events do.
        pan.setAllowedTouchTypes(&NSArray::<NSNumber>::new());
        pan.setAllowedScrollTypesMask(UIScrollTypeMask::All);
        pan.setMaximumNumberOfTouches(0);
        pan.setCancelsTouchesInView(false);
        self.addGestureRecognizer(&pan);
        self.ivars().pan.replace(Some(pan));
    }

    /// Reports each touch contact in `touches` as its own pointer transition.
    ///
    /// A contact keeps its [`PointerId`] for its whole lifetime; an unknown
    /// contact's move or release is dropped instead of inventing a press the
    /// consumer never saw. The Apple Pencil carries pressure and tilt; a
    /// direct finger is a touch, and an indirect pointer is the mouse.
    fn report_touches(&self, phase: PointerPhase, touches: &NSSet<UITouch>) {
        for touch in touches.iter() {
            let address = Retained::as_ptr(&touch) as usize;
            let point = touch.locationInView(Some(self));
            let position = [point.x as f32, point.y as f32];
            let device = touch_device(&touch);
            let sample = match phase {
                PointerPhase::Down => Some(
                    self.ivars()
                        .pointers
                        .borrow_mut()
                        .track(address, position, device),
                ),
                PointerPhase::Move => self.ivars().pointers.borrow_mut().update(address, position),
                PointerPhase::Up | PointerPhase::Cancel => {
                    let Some(pointer) = self.ivars().pointers.borrow_mut().release(address) else {
                        continue;
                    };
                    Some(input::TouchSample {
                        id: pointer.id,
                        previous: Some(pointer.position),
                    })
                }
                _ => None,
            };
            let Some(sample) = sample else {
                continue;
            };
            let delta = sample.previous.map_or([0.0, 0.0], |previous| {
                [position[0] - previous[0], position[1] - previous[1]]
            });
            let (pressure, tilt) = if device == PointerDevice::Pen {
                let pressure =
                    input::normalize_pressure(touch.force(), touch.maximumPossibleForce())
                        .unwrap_or(0.0);
                let tilt = input::pencil_tilt_degrees(
                    touch.altitudeAngle(),
                    touch.azimuthAngleInView(Some(self)),
                );
                (pressure, tilt)
            } else {
                (0.0, [0.0; 2])
            };
            let mut pointer = PointerInput::new(phase, position);
            pointer.delta = delta;
            pointer.pointer = sample.id;
            pointer.device = device;
            pointer.pressure = pressure;
            pointer.tilt = tilt;
            self.send(RenderUpdate::Input(RenderInput::Pointer(pointer)));
        }
    }

    /// Reports the pinch recognizer's cumulative scale as per-sample ratios.
    fn pinch_event(&self, recognizer: &UIPinchGestureRecognizer) {
        let Some(phase) = input::map_gesture_phase(recognizer.state().0) else {
            return;
        };
        let point = recognizer.locationInView(Some(self));
        let position = [point.x as f32, point.y as f32];
        let scale = recognizer.scale();
        let magnification = match phase {
            GesturePhase::Begin => {
                self.ivars().pinch_scale.set(scale);
                0.0
            }
            GesturePhase::Change => {
                let previous = self.ivars().pinch_scale.get();
                let ratio = if previous > 0.0 && scale.is_finite() && scale > 0.0 {
                    scale / previous - 1.0
                } else {
                    0.0
                };
                if scale.is_finite() && scale > 0.0 {
                    self.ivars().pinch_scale.set(scale);
                }
                if ratio.is_finite() { ratio as f32 } else { 0.0 }
            }
            GesturePhase::End => {
                self.ivars().pinch_scale.set(1.0);
                0.0
            }
            _ => 0.0,
        };
        self.send(RenderUpdate::Input(RenderInput::Pinch {
            phase,
            position,
            magnification,
            rotation: 0.0,
        }));
    }

    /// Reports the pointer hover stream: enter, moves with a delta, leave.
    fn hover_event(&self, recognizer: &UIHoverGestureRecognizer) {
        let Some(phase) = input::map_gesture_phase(recognizer.state().0) else {
            return;
        };
        let point = recognizer.locationInView(Some(self));
        let position = [point.x as f32, point.y as f32];
        let pointer_phase = match phase {
            GesturePhase::Begin => PointerPhase::Enter,
            GesturePhase::Change => PointerPhase::Move,
            GesturePhase::End => PointerPhase::Leave,
            _ => return,
        };
        let previous = self.ivars().hover_at.replace(Some(position));
        if pointer_phase == PointerPhase::Leave {
            self.ivars().hover_at.set(None);
        }
        let mut input = PointerInput::new(pointer_phase, position);
        if pointer_phase == PointerPhase::Move
            && let Some(previous) = previous
        {
            input.delta = [position[0] - previous[0], position[1] - previous[1]];
        }
        input.pointer = PointerId(0);
        input.device = PointerDevice::Mouse;
        self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
    }

    /// Reports the indirect scroll pan as incremental scroll events.
    fn scroll_pan_event(&self, recognizer: &UIPanGestureRecognizer) {
        let state = recognizer.state();
        if !matches!(
            state,
            UIGestureRecognizerState::Began
                | UIGestureRecognizerState::Changed
                | UIGestureRecognizerState::Ended
                | UIGestureRecognizerState::Cancelled
                | UIGestureRecognizerState::Failed
        ) {
            return;
        }
        let point = recognizer.locationInView(Some(self));
        let position = [point.x as f32, point.y as f32];
        let translation = recognizer.translationInView(Some(self));
        let current = [translation.x, translation.y];
        if state == UIGestureRecognizerState::Began {
            // A pan starts with UIKit's recognition slop already in the
            // translation; report it as the first delta from zero.
            self.ivars().scroll_translation.set([0.0, 0.0]);
        }
        let previous = self.ivars().scroll_translation.get();
        let delta = [current[0] - previous[0], current[1] - previous[1]];
        if matches!(
            state,
            UIGestureRecognizerState::Ended
                | UIGestureRecognizerState::Cancelled
                | UIGestureRecognizerState::Failed
        ) {
            self.ivars().scroll_translation.set([0.0, 0.0]);
        } else {
            self.ivars().scroll_translation.set(current);
        }
        if delta[0] == 0.0 && delta[1] == 0.0 {
            return;
        }
        self.send(RenderUpdate::Input(RenderInput::Scroll {
            position,
            delta: [delta[0] as f32, delta[1] as f32],
            precise: true,
            modifiers: nsh_render_core::Modifiers::default(),
        }));
    }

    /// Reports every `UIPress` carrying a hardware `UIKey`; returns whether
    /// at least one was handled (so the caller passes the rest to super).
    fn report_presses(&self, presses: &NSSet<UIPress>, phase: KeyPhase) -> bool {
        let mtm = MainThreadMarker::new().expect("UIKit delivers presses on the main thread");
        let mut handled = false;
        for press in presses.iter() {
            let Some(key) = press.key(mtm) else {
                continue;
            };
            handled = true;
            let modifiers =
                input::map_modifiers(usize::try_from(key.modifierFlags().0).unwrap_or(0));
            let key = key_from_uikey(&key);
            self.send(RenderUpdate::Input(RenderInput::Key {
                phase,
                key,
                modifiers,
            }));
        }
        handled
    }

    /// Cancels every active touch and the hover pointer (the view was
    /// hidden, left its window or lost the surface).
    fn cancel_active_pointers(&self) {
        let drained = self.ivars().pointers.borrow_mut().clear();
        for pointer in drained {
            let mut input = PointerInput::new(PointerPhase::Cancel, pointer.position);
            input.pointer = pointer.id;
            input.device = pointer.device;
            self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
        }
        if let Some(position) = self.ivars().hover_at.replace(None) {
            let mut input = PointerInput::new(PointerPhase::Leave, position);
            input.pointer = PointerId(0);
            input.device = PointerDevice::Mouse;
            self.send(RenderUpdate::Input(RenderInput::Pointer(input)));
        }
    }

    /// Tears the view's callbacks down: no update sink, gesture recognizer
    /// target or captured source survives `IosHost::drop`.
    pub(crate) fn detach(&self) {
        // Drop the callbacks first so nothing below can reach the source.
        self.ivars().updates.replace(None);
        self.ivars().view.replace(None);
        self.ivars().clock.replace(None);
        self.ivars().targets.replace(None);
        self.ivars().capture.replace(None);
        self.ivars().focusable.set(false);
        if self.isFirstResponder() {
            let _ = self.resignFirstResponder();
        }
        if let Some(pinch) = self.ivars().pinch.borrow_mut().take() {
            self.removeGestureRecognizer(&pinch);
            // SAFETY: detaching this view's action from the recognizer
            // before dropping it.
            unsafe { pinch.removeTarget_action(Some(self), Some(sel!(handlePinch:))) };
        }
        if let Some(hover) = self.ivars().hover.borrow_mut().take() {
            self.removeGestureRecognizer(&hover);
            // SAFETY: detaching this view's action from the recognizer
            // before dropping it.
            unsafe { hover.removeTarget_action(Some(self), Some(sel!(handleHover:))) };
        }
        if let Some(pan) = self.ivars().pan.borrow_mut().take() {
            self.removeGestureRecognizer(&pan);
            // SAFETY: detaching this view's action from the recognizer
            // before dropping it.
            unsafe { pan.removeTarget_action(Some(self), Some(sel!(handleScrollPan:))) };
        }
        // Active contacts and gesture state die with the callbacks; no
        // cancel event is invented after the source was shut down.
        let _ = self.ivars().pointers.borrow_mut().clear();
        self.ivars().hover_at.set(None);
        self.ivars().pinch_scale.set(1.0);
        self.ivars().scroll_translation.set([0.0; 2]);
        self.ivars().focused.set(false);
    }
}

/// The pointer device a `UITouch` reports.
fn touch_device(touch: &UITouch) -> PointerDevice {
    let kind = touch.r#type();
    if kind == UITouchType::Pencil {
        PointerDevice::Pen
    } else if kind == UITouchType::IndirectPointer {
        PointerDevice::Mouse
    } else {
        PointerDevice::Touch
    }
}

/// The portable key a `UIKey` names: by its HID usage, with the reported
/// characters as a fallback for a usage outside the portable map.
fn key_from_uikey(key: &UIKey) -> Key {
    match input::map_hid_usage(key.keyCode().0) {
        Key::Other(raw) => {
            let characters = key.characters().to_string();
            input::map_characters(&characters).unwrap_or(Key::Other(raw))
        }
        key => key,
    }
}

/// The view's physical extent and effective scale, as the renderer hears
/// them: `logical × display_scale × render_scale` and
/// `display_scale × render_scale` respectively.
pub(crate) fn extent(view: &NativeRenderView) -> (PhysicalSize, f32) {
    let display_scale = display_scale(view);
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

/// The display scale: the trait collection's when resolved, else the
/// window screen's, else the main screen's, clamped to at least `1.0`.
#[allow(deprecated)]
fn display_scale(view: &NativeRenderView) -> f64 {
    let mtm = MainThreadMarker::new().expect("view geometry is read on the main thread");
    // SAFETY: a main-thread trait getter; `displayScale` is 0 before traits
    // resolve, so the window and main screen back it up.
    let trait_scale = unsafe { view.traitCollection().displayScale() };
    let scale = if trait_scale.is_finite() && trait_scale > 0.0 {
        trait_scale
    } else if let Some(window) = view.window() {
        let window_scale = window.screen().scale();
        if window_scale.is_finite() && window_scale > 0.0 {
            window_scale
        } else {
            objc2_ui_kit::UIScreen::mainScreen(mtm).scale()
        }
    } else {
        objc2_ui_kit::UIScreen::mainScreen(mtm).scale()
    };
    if scale.is_finite() && scale > 0.0 {
        scale.max(1.0)
    } else {
        1.0
    }
}

/// Recomputes the extent and scale, sets the layer's contents scale and
/// tells the target pool and source about any change.
pub(crate) fn resize(view: &NativeRenderView) {
    let (size, scale) = extent(view);
    let layer = view.layer();
    let contents_scale = f64::from(scale);
    crate::presenter::quiet(|| layer.setContentsScale(contents_scale));
    // The pool moves first: a source that calls `targets.description()` or
    // `targets.acquire()` from its own `resize` must already see the new
    // extent and the bumped pool generation.
    if let Some(targets) = view.ivars().targets.borrow().as_ref() {
        targets.resize(size);
    }
    let next = (size, scale);
    if view.ivars().last_extent.get() == Some(next) {
        return;
    }
    view.ivars().last_extent.set(Some(next));
    if let Some(target) = view.ivars().view.borrow().as_ref() {
        target.set_scale_factor(scale);
        target.set_render_scale(view.ivars().render_scale.get());
        target.resize(size);
    }
}
