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
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use dispatch2::DispatchQueue;
pub use nsh_platform_macos::Components;
use nsh_platform_macos::{
    ComponentContext, NativeComponent,
    objc2::{
        DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
        rc::Retained,
        runtime::{AnyObject, NSObject},
    },
    objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRepPropertyKey, NSEvent, NSResponder, NSView,
    },
    objc2_foundation::{NSDictionary, NSObjectProtocol, NSSize},
};
use nsh_render::{
    FrameGate, PhysicalSize, PointerPhase, RenderFrame, RenderInput, RenderStats, SceneUpdate,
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
    })
}

#[derive(Default)]
struct NativeRenderViewIvars {
    handle: RefCell<Option<WgpuHandle>>,
    clock: RefCell<Option<clock::Clock>>,
    /// The capture path and the frame serial to capture from.
    capture: RefCell<Option<(std::path::PathBuf, u64)>>,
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
            self.send_pointer(PointerPhase::Down, event);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Move, event);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            self.send_pointer(PointerPhase::Up, event);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, event: &NSEvent) {
            let position = self.position(event);
            self.send(SceneUpdate::Input(RenderInput::Scroll {
                position,
                delta: [event.scrollingDeltaX() as f32, event.scrollingDeltaY() as f32],
                precise: event.hasPreciseScrollingDeltas(),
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

    fn send_pointer(&self, phase: PointerPhase, event: &NSEvent) {
        self.send(SceneUpdate::Input(RenderInput::Pointer {
            phase,
            position: self.position(event),
            delta: [event.deltaX() as f32, event.deltaY() as f32],
        }));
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
