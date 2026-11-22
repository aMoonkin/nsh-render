//! AppKit native-component registration and the macOS presenter for
//! nsh-render.
//!
//! A Metal device renders into retained, sRGB-tagged IOSurfaces that the
//! layer shows as its contents: that path copies no pixels through the CPU.
//! A surface that cannot be allocated falls back to the portable RGBA
//! readback path, which makes one `sRGB` `CGImage` per frame.

#![cfg(target_os = "macos")]

use std::{
    cell::RefCell,
    ptr::NonNull,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
pub use nsh_platform_macos::Components;
use nsh_platform_macos::{
    ComponentContext, NativeComponent,
    objc2::{
        AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::{Retained, Weak},
        runtime::{AnyObject, NSObject, ProtocolObject},
    },
    objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRepPropertyKey, NSEvent, NSEventSubtype, NSResponder,
        NSTrackingArea, NSTrackingAreaOptions, NSView, NSWindow, NSWindowDidBecomeKeyNotification,
        NSWindowDidResignKeyNotification,
    },
    objc2_foundation::{
        NSDictionary, NSNotification, NSNotificationCenter, NSObjectProtocol, NSRect, NSSize,
    },
};
use nsh_render::{
    ButtonMask, FrameGate, Key, KeyPhase, PhysicalSize, PointerButton, PointerDevice, PointerId,
    PointerInput, PointerPhase, PresentMode, RenderFrame, RenderInput, RenderStats, SceneUpdate,
};
use nsh_render_wgpu::{
    RenderEvent, SharedIOSurface, WgpuDeviceDomain, WgpuFrame, WgpuHandle, WgpuScene,
};
use objc2_core_foundation::CGRect;
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetBytesPerRow,
    CGBitmapContextGetData, CGColorSpace, CGImage, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};
use objc2_quartz_core::{CALayer, kCAGravityResize};
use serde_json::{Value as JsonValue, json};

mod clock;
mod input;

/// Registers a wgpu scene as an NSH native component.
pub fn register_wgpu<S, F>(
    components: &Components,
    name: &'static str,
    domain: WgpuDeviceDomain,
    make_scene: F,
) where
    S: WgpuScene,
    F: Fn() -> S + 'static,
{
    components.register(
        name,
        Rc::new(move |context| {
            Box::new(NativeRenderComponent::new(
                context,
                domain.clone(),
                &make_scene,
            ))
        }),
    );
}

struct NativeRenderComponent {
    view: Retained<NativeRenderView>,
    handle: WgpuHandle,
    presenter: MainThreadView,
}

impl NativeRenderComponent {
    fn new<S: WgpuScene>(
        context: ComponentContext,
        domain: WgpuDeviceDomain,
        make_scene: &dyn Fn() -> S,
    ) -> Self {
        let mtm = MainThreadMarker::new().expect("native components mount on the main thread");
        // SAFETY: NSView's designated initializer.
        let view: Retained<NativeRenderView> = unsafe {
            msg_send![super(NativeRenderView::alloc(mtm).set_ivars(NativeRenderViewIvars::default())), initWithFrame: CGRect::ZERO]
        };
        view.setWantsLayer(true);
        if let Some(layer) = view.layer() {
            // SAFETY: an immutable Core Animation constant.
            layer.setContentsGravity(unsafe { kCAGravityResize });
        }

        let presenter = MainThreadView::new(&view);
        let frame_sink = Arc::new({
            let presenter = presenter.clone();
            move |frame: WgpuFrame| {
                let presenter = presenter.clone();
                DispatchQueue::main().exec_sync(move || presenter.present(frame));
            }
        });
        let business_context = context.clone();
        let error_context = context.clone();
        let stats_context = context.clone();
        let event_sink = Arc::new(move |event: RenderEvent| match event {
            RenderEvent::Business { name, data } => business_context.emit(&name, data),
            RenderEvent::Error(error) => error_context.emit(
                "error",
                json!({ "code": error.code, "message": error.message }),
            ),
            RenderEvent::Stats(stats) => stats_context.emit("frameStats", stats_json(stats)),
            _ => {}
        });
        let handle = domain.spawn(make_scene(), frame_sink, event_sink);
        view.ivars().handle.replace(Some(handle.clone()));
        view.ivars()
            .self_weak
            .replace(Some(Weak::from_retained(&view)));
        // The view's display link drives the domain's clock while the
        // viewport shows; dropped before the worker shuts down.
        view.ivars()
            .clock
            .replace(Some(clock::Clock::new(&view, domain, handle.clone())));
        if let Some(path) = std::env::var_os("NSH_RENDER_CAPTURE") {
            // `NSH_RENDER_CAPTURE_AFTER=<serial>` delays the capture past
            // the first frames (default 8), so a run can capture a settled
            // or a recovered viewport instead of the startup one.
            let after = std::env::var_os("NSH_RENDER_CAPTURE_AFTER")
                .and_then(|after| after.to_str().map(str::to_owned))
                .and_then(|after| after.parse::<u64>().ok())
                .filter(|after| *after >= 1)
                .unwrap_or(8);
            view.ivars().capture.replace(Some((path.into(), after)));
        }
        resize(&view);
        Self {
            view,
            handle,
            presenter,
        }
    }
}

impl Drop for NativeRenderComponent {
    fn drop(&mut self) {
        self.presenter.alive.store(false, Ordering::Release);
        // The clock goes first: no link fires and no notification reaches
        // the view after this.
        self.view.ivars().clock.replace(None);
        // The window-key observers go next: no late focus or cancel can
        // reach the worker after its shutdown.
        self.view.observe_window_key_status(None);
        self.handle.shutdown();
    }
}

impl NativeComponent for NativeRenderComponent {
    fn view(&self) -> Retained<NSView> {
        Retained::into_super(self.view.clone())
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        if name == "paused" {
            self.handle
                .set_continuous(!value.and_then(JsonValue::as_bool).unwrap_or(false));
        } else if name == "frameRate" {
            // The viewport's frame-rate cap (`None`: the domain-level
            // `WgpuOptions::frame_rate` fallback).
            let rate = value
                .and_then(JsonValue::as_f64)
                .map(|rate| rate.round() as u32)
                .filter(|rate| *rate >= 1);
            self.handle.set_frame_rate(rate);
        }
        self.handle.update(SceneUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        self.handle.update(SceneUpdate::Command {
            name: name.into(),
            args: args.clone(),
        });
    }

    fn set_animated_number(&mut self, name: &str, value: f64) {
        self.handle.update(SceneUpdate::AnimatedNumber {
            name: name.into(),
            value,
        });
    }

    fn set_animated_color(&mut self, name: &str, value: u32) {
        self.handle.update(SceneUpdate::AnimatedColor {
            name: name.into(),
            value,
        });
    }
}

fn stats_json(stats: RenderStats) -> JsonValue {
    let present_mode = match stats.present_mode {
        PresentMode::IoSurface => "iosurface",
        PresentMode::SharedTexture => "sharedTexture",
        PresentMode::DmaBuf => "dmaBuf",
        PresentMode::Readback => "readback",
        // A mode this build does not know yet: report it as readback
        // rather than as a zero-copy path it may not be.
        _ => "readback",
    };
    json!({
        "submitted": stats.submitted,
        "displayed": stats.displayed,
        "coalesced": stats.coalesced,
        "ticks": stats.ticks,
        "rendered": stats.rendered,
        "skippedInvisible": stats.skipped_invisible,
        "skippedCapped": stats.skipped_capped,
        "skippedBusy": stats.skipped_busy,
        "tickTimestamp": stats.tick_timestamp,
        "tickInterval": stats.tick_interval,
        "effectiveRate": stats.effective_rate,
        "presentMode": present_mode,
        "generation": stats.generation,
        "targetWidth": stats.target.width,
        "targetHeight": stats.target.height,
        "targetBytes": stats.target_bytes,
        "poolSlots": stats.pool_slots,
        "poolInFlight": stats.pool_in_flight,
        "readbackBytes": stats.readback_bytes,
        "updateMs": stats.update_ms,
        "updateMsMax": stats.update_ms_max,
        "encodeMs": stats.encode_ms,
        "encodeMsMax": stats.encode_ms_max,
        "presentMs": stats.present_ms,
        "presentMsMax": stats.present_ms_max,
        "slotCycleMs": stats.slot_cycle_ms,
        "slotCycleMsMax": stats.slot_cycle_ms_max,
    })
}

#[derive(Default)]
struct NativeRenderViewIvars {
    handle: RefCell<Option<WgpuHandle>>,
    clock: RefCell<Option<clock::Clock>>,
    /// The capture path and the frame serial to capture from.
    capture: RefCell<Option<(std::path::PathBuf, u64)>>,
    /// The pointer buttons currently held, in press order: the source of
    /// the `buttons` mask and of the cancels sent when a drag is
    /// interrupted.
    held_buttons: RefCell<Vec<PointerButton>>,
    /// A weak self-reference, captured by the window-key notification
    /// blocks (set at component creation).
    self_weak: RefCell<Option<Weak<NativeRenderView>>>,
    /// The tokens of the window-key notification observers.
    key_observers: RefCell<Vec<Retained<ProtocolObject<dyn NSObjectProtocol>>>>,
}

define_class!(
    #[unsafe(super(NSView, NSResponder, NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = NativeRenderViewIvars]
    #[name = "NshRenderNativeView"]
    struct NativeRenderView;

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
    fn observe_window_key_status(&self, window: Option<&NSWindow>) {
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

fn resize(view: &NativeRenderView) {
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

#[derive(Clone)]
struct MainThreadView {
    address: usize,
    alive: Arc<AtomicBool>,
    gate: Arc<Mutex<FrameGate>>,
}

impl MainThreadView {
    fn new(view: &NativeRenderView) -> Self {
        Self {
            address: view as *const NativeRenderView as usize,
            alive: Arc::new(AtomicBool::new(true)),
            gate: Arc::new(Mutex::new(FrameGate::default())),
        }
    }

    fn present(self, frame: WgpuFrame) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        // A frame from a superseded device generation must never reach the
        // layer: drop it here, at the presenter. This is the last line of
        // defense — the worker already abandons a dead generation's frames
        // with its completion channel, but a queued presentation can still
        // outlive the generation that produced it.
        let current = self
            .gate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .accept(frame.serial(), frame.generation());
        if !current {
            return;
        }
        // SAFETY: this method only runs on the main queue. The component owns
        // the view until its Drop sets `alive` false on that same thread, so a
        // queued presentation can never dereference the view after teardown.
        let view = unsafe { &*(self.address as *const NativeRenderView) };
        present(view, frame);
    }
}

// SAFETY: the address is only dereferenced by `present` on the main queue;
// cross-thread access to this value is limited to cloning and the alive flag.
unsafe impl Send for MainThreadView {}
// SAFETY: the same main-queue-only dereference rule permits sharing the value.
unsafe impl Sync for MainThreadView {}

fn present(view: &NativeRenderView, frame: WgpuFrame) {
    let serial = frame.serial();
    match frame {
        WgpuFrame::Readback(frame) => present_readback(view, &frame),
        WgpuFrame::Surface { surface, .. } => present_surface(view, &surface),
    }
    let capture = view
        .ivars()
        .capture
        .borrow_mut()
        .take_if(|(_, after)| serial >= *after);
    if let Some((path, _)) = capture {
        capture_window(view, &path);
    }
}

fn present_surface(view: &NativeRenderView, surface: &SharedIOSurface) {
    // SAFETY: an IOSurface is a valid CALayer contents object and is retained
    // for this call. No pixel mapping or CPU readback occurs on this path.
    let object = unsafe {
        Retained::retain(
            (surface.as_ref() as *const nsh_render_wgpu::IOSurfaceRef)
                .cast_mut()
                .cast::<AnyObject>(),
        )
    };
    if let Some(layer) = view.layer() {
        // SAFETY: `object` holds a valid IOSurface.
        unsafe { layer.setContents(object.as_deref()) };
    }
}

fn present_readback(view: &NativeRenderView, frame: &RenderFrame) {
    let Some(image) = rgba_image(frame) else {
        return;
    };
    // SAFETY: a CGImage is a valid CALayer contents object, toll-free bridged
    // to AnyObject and retained for the duration of this call.
    let object =
        unsafe { Retained::retain((&*image as *const CGImage).cast_mut().cast::<AnyObject>()) };
    if let Some(layer) = view.layer() {
        // SAFETY: `object` holds a valid CGImage.
        unsafe { layer.setContents(object.as_deref()) };
    }
}

fn capture_window(view: &NativeRenderView, path: &std::path::Path) {
    let Some(window) = view.window() else {
        log::warn!("capture requested before the render view had a window");
        return;
    };
    let Some(root) = window.contentView() else {
        log::warn!("capture requested before the window had content");
        return;
    };
    let bounds = root.bounds();
    let Some(rep) = root.bitmapImageRepForCachingDisplayInRect(bounds) else {
        log::warn!("cannot allocate the AppKit capture bitmap");
        return;
    };
    root.cacheDisplayInRect_toBitmapImageRep(bounds, &rep);
    let properties = NSDictionary::<NSBitmapImageRepPropertyKey, AnyObject>::new();
    // SAFETY: an empty property dictionary is valid for PNG encoding.
    let data =
        unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties) };
    match data {
        Some(data) => match std::fs::write(path, data.to_vec()) {
            Ok(()) => log::info!("wrote AppKit capture to {}", path.display()),
            Err(error) => log::warn!("cannot write {}: {error}", path.display()),
        },
        None => log::warn!("cannot encode the AppKit capture as PNG"),
    }
}

/// Copies one complete RGBA frame into an sRGB CGImage on the UI thread.
fn rgba_image(frame: &RenderFrame) -> Option<objc2_core_foundation::CFRetained<CGImage>> {
    let width = frame.size.width as usize;
    let height = frame.size.height as usize;
    if width == 0 || height == 0 || frame.pixels.len() != width * height * 4 {
        return None;
    }
    // SAFETY: an immutable Core Graphics constant.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    // SAFETY: Core Graphics allocates the destination pixels. Each source row
    // is copied into its own stride while the bitmap context remains alive.
    unsafe {
        let context = CGBitmapContextCreate(
            std::ptr::null_mut(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        )?;
        let data = CGBitmapContextGetData(Some(&context)).cast::<u8>();
        if data.is_null() {
            return None;
        }
        let stride = CGBitmapContextGetBytesPerRow(Some(&context));
        let pixels = std::slice::from_raw_parts_mut(data, stride * height);
        for (row, source) in frame.pixels.chunks_exact(width * 4).enumerate() {
            pixels[row * stride..row * stride + width * 4].copy_from_slice(source);
        }
        CGBitmapContextCreateImage(Some(&context))
    }
}

// Keep the presenter layer type in the public dependency graph: a later
// IOSurface presenter uses the same layer without changing scene code.
#[allow(dead_code)]
fn layer_type(_: &CALayer) {}
