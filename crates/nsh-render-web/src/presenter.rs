//! The web presenter: the host side of the renderer interface.
//!
//! This is the web's counterpart of the macOS and Windows hosts, written
//! against `nsh-render-core` alone: frames in, screen out. It attaches one
//! [`Renderer`] per view, owns the driven clock on
//! `requestAnimationFrame` (armed only while the view is visible and
//! non-empty), forwards visibility, size, scale, the frame-rate cap and
//! shutdown to the source's [`SourceView`], and reports statistics and
//! events through the same [`EventSink`] the native hosts use.
//!
//! With a page `<canvas>` attached before start, the presenter builds a
//! [`WebTargetPool`](crate::targets::WebTargetPool) and puts it in the
//! binding: the source draws into the canvas itself. Without one it presents
//! [`Frame::Readback`] frames as PNG bytes on the component's surface.
//!
//! The browser's page visibility is read here through `document`; the
//! element's intersection with the page is the caller's to report
//! ([`WebPresenter::set_intersecting`]), because an NSH element is not
//! addressable from WebAssembly and the JS realm has no intersection
//! observer.

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use nsh_render_component::gated_frame_sink;
use nsh_render_core::{
    AttachedView, EventSink, Frame, FrameClock, FrameOutlet, PhysicalSize, RenderEvent,
    RenderUpdate, ViewBinding,
    protocol::{CaptureCommand, capture_ready_json, events},
};
use wasm_bindgen::{JsCast, closure::Closure};

use crate::png::png_bytes_with_alpha;
use crate::targets::{WebTargetPool, queue_capture};

/// One frame the presenter encoded for the component's surface.
pub struct PresentedFrame {
    /// The frame as PNG bytes, for the component's `Blob` URL.
    pub png: Vec<u8>,
    /// The frame's physical extent.
    pub size: PhysicalSize,
    /// The delivery serial the view's [`FrameOutlet`] stamped.
    pub serial: u64,
}

/// Where the presenter hands frames: the component's surface.
pub type WebSurface = Arc<dyn Fn(PresentedFrame) + Send + Sync + 'static>;

/// The newest presented frame, kept so a `capture` command can answer with
/// its PNG bytes. The browser has no filesystem, so the bytes are the only
/// answer the web can give.
#[derive(Clone)]
struct LatestPng {
    png: Vec<u8>,
    size: PhysicalSize,
}

/// Emits the one `captureReady` answer for `command` from `png`.
fn answer_capture(sink: &EventSink, command: CaptureCommand, size: PhysicalSize, png: &[u8]) {
    (sink)(RenderEvent::Business {
        name: events::CAPTURE_READY.into(),
        data: capture_ready_json(
            command.request_id,
            size.width,
            size.height,
            // The browser has no filesystem: the bytes are the answer.
            None,
            Some(png),
        ),
    });
}

/// The window the presenter arms its clock on and reads the page's
/// visibility from.
fn window() -> web_sys::Window {
    web_sys::window().expect("the web presenter runs in a browser window")
}

fn document() -> web_sys::Document {
    window()
        .document()
        .expect("the web presenter runs in a browser window")
}

/// One attached view: its source, its control channel and the liveness flag
/// the frame sink checks before touching the surface.
struct Attach {
    source: Arc<dyn nsh_render_core::Renderer>,
    attached: AttachedView,
    /// The flag the sink drops deliveries on after shutdown.
    alive: Arc<AtomicBool>,
    /// Whether the host ticks this source (only a driven source is armed).
    driven: bool,
    /// The host-owned canvas pool a stage 2 source draws into. Absent when
    /// no canvas was attached: the presenter keeps the stage 1 PNG path.
    pool: Option<WebTargetPool>,
}

/// The presenter's mutable state. WebAssembly here is single-threaded; the
/// frame sink's captures are the only state shared across the `Send + Sync`
/// boundary (the outlet's `FrameSink` requires it).
struct PresenterState {
    attach: Option<Attach>,
    /// The rAF request in flight, while the clock is armed.
    raf_handle: Option<i32>,
    /// The clock callback, kept for the presenter's lifetime.
    tick_closure: Option<Closure<dyn FnMut(f64)>>,
    /// The page-visibility listener, kept so shutdown removes it.
    visibility_closure: Option<Closure<dyn FnMut(web_sys::Event)>>,
    /// The last tick's rAF timestamp, in milliseconds.
    last_tick_ms: Option<f64>,
    /// `document.hidden`, inverted; the visibilitychange listener keeps it.
    page_visible: bool,
    /// Whether the element intersects the page, as the host last reported.
    intersecting: bool,
    /// The visibility last reported to the source (sources start visible).
    reported_visible: bool,
    /// The CSS size the host last reported.
    css_width: f64,
    css_height: f64,
    /// Logical-to-physical scale; defaults to `window.devicePixelRatio`.
    scale: f64,
    /// The viewport's render scale (`1.0`: native resolution).
    render_scale: f64,
    /// The physical target extent derived from the CSS size and both scales.
    physical: PhysicalSize,
}

impl PresenterState {
    /// Whether the source should render: the page is visible and the
    /// element intersects it.
    fn visible(&self) -> bool {
        self.page_visible && self.intersecting
    }

    /// Whether the rAF clock should run: a driven source is attached to a
    /// visible, non-empty view. A pushing source owns its loop and is never
    /// armed or ticked.
    fn armed(&self) -> bool {
        self.attach.as_ref().is_some_and(|attach| attach.driven)
            && self.visible()
            && !self.physical.is_empty()
    }

    /// Arms or cancels the rAF loop for the current state. The browser
    /// fires the callback once per request, so the loop re-arms itself on
    /// every tick; a canceled or disarmed state only ever clears the
    /// pending request.
    fn update_clock(&mut self) {
        if self.armed() {
            if self.raf_handle.is_some() {
                return;
            }
            let closure = self
                .tick_closure
                .as_ref()
                .expect("the clock callback lives for the presenter");
            let handle = window()
                .request_animation_frame(closure.as_ref().unchecked_ref())
                .expect("request an animation frame");
            self.raf_handle = Some(handle);
            return;
        }
        self.cancel_clock();
    }

    /// Stops the clock: cancels the pending request and forgets the tick
    /// baseline, so a re-armed clock restarts at the display's rate.
    fn cancel_clock(&mut self) {
        if let Some(handle) = self.raf_handle.take() {
            let _ = window().cancel_animation_frame(handle);
        }
        self.last_tick_ms = None;
    }

    /// Plans one rAF tick: clears the pending request, applies the
    /// frame-rate cap, and returns the source with its timing when it should
    /// tick. The caller runs the source after this borrow is released, so a
    /// synchronous callback back into the presenter cannot panic.
    fn begin_tick(
        &mut self,
        time_ms: f64,
    ) -> Option<(Arc<dyn nsh_render_core::Renderer>, f64, f64)> {
        self.raf_handle = None;
        let now = time_ms / 1000.0;
        let capped_early = match self.attach.as_ref() {
            Some(attach) => attach
                .source
                .max_frame_rate()
                .zip(self.last_tick_ms)
                .is_some_and(|(rate, last)| time_ms + 0.01 < last + 1000.0 / f64::from(rate)),
            None => false,
        };
        if capped_early {
            return None;
        }
        let interval = self
            .last_tick_ms
            .map_or(1.0 / 60.0, |last| (now - last / 1000.0).max(0.0));
        self.last_tick_ms = Some(time_ms);
        self.attach
            .as_ref()
            .map(|attach| (Arc::clone(&attach.source), now, interval))
    }

    /// The page visibility or the reported intersection changed: report the
    /// combined visibility to the source and re-evaluate the clock.
    fn visibility_changed(&mut self) {
        let visible = self.visible();
        if self.reported_visible == visible {
            self.update_clock();
            return;
        }
        self.reported_visible = visible;
        if let Some(attach) = &self.attach {
            attach.attached.view.set_visible(visible);
        }
        self.update_clock();
    }

    /// The effective logical-to-physical factor: display × render scale.
    fn effective_scale(&self) -> f32 {
        nsh_render_component::control::effective_scale(self.scale, self.render_scale as f32)
    }

    /// Derives the physical extent from the CSS size and both scales,
    /// reports a change to the source and re-evaluates the clock (a
    /// zero-sized view disarms it).
    fn apply_size(&mut self) {
        let physical = nsh_render_component::control::physical_size(
            self.css_width,
            self.css_height,
            self.scale,
            self.render_scale as f32,
        );
        if physical == self.physical {
            self.update_clock();
            return;
        }
        self.physical = physical;
        if let Some(attach) = &self.attach {
            // The host's pool follows the extent *before* the source hears
            // about it, so the next acquire reports the new size (the same
            // ordering the macOS and Windows hosts keep).
            if let Some(pool) = &attach.pool {
                pool.resize(physical);
            }
            attach.attached.view.resize(physical);
        }
        self.update_clock();
    }
}

/// The web presenter: one view's host-side end of the renderer
/// interface.
///
/// The presenter is not generic: it stores the source type-erased, as the
/// native hosts store theirs behind their own component types. Everything
/// lives on the browser's main thread; `Drop` is the teardown
/// ([`WebPresenter::shutdown`] spelled out).
pub struct WebPresenter {
    state: Rc<RefCell<PresenterState>>,
    surface: WebSurface,
    events: EventSink,
    /// The host's `<canvas>`, when the page registered one. A source attached
    /// with it renders into the canvas (stage 2); without one the presenter
    /// keeps the stage 1 PNG path.
    canvas: Option<web_sys::HtmlCanvasElement>,
    /// The newest presented frame's PNG bytes, for a capture.
    latest: Arc<Mutex<Option<LatestPng>>>,
    /// Captures asked for before the first frame was presented (a pre-start
    /// capture replayed during `start()`, say): the next presented frame
    /// answers them, as the native hosts' queued captures are.
    pending_captures: Arc<Mutex<Vec<CaptureCommand>>>,
}

impl WebPresenter {
    /// Creates the presenter: registers the page-visibility listener and
    /// primes the scale factor from `window.devicePixelRatio`. `surface`
    /// receives the frames ready for the component; `events` is the same
    /// sink the native hosts forward statistics and errors through.
    /// `canvas` is the page's `<canvas>` when one was attached before start;
    /// with it the source draws into the canvas and no frame is encoded.
    pub fn new(
        surface: WebSurface,
        events: EventSink,
        canvas: Option<web_sys::HtmlCanvasElement>,
    ) -> Self {
        let state = Rc::new(RefCell::new(PresenterState {
            attach: None,
            raf_handle: None,
            tick_closure: None,
            visibility_closure: None,
            last_tick_ms: None,
            page_visible: !document().hidden(),
            intersecting: true,
            reported_visible: true,
            css_width: 0.0,
            css_height: 0.0,
            scale: window().device_pixel_ratio(),
            render_scale: 1.0,
            physical: PhysicalSize::default(),
        }));
        let tick = Closure::new({
            let weak = Rc::downgrade(&state);
            move |time_ms: f64| {
                let Some(state) = weak.upgrade() else {
                    return;
                };
                // Prepare under the borrow, then release it before the
                // source runs: its tick can present a frame synchronously and
                // call back into the presenter.
                crate::borrow::outside(
                    &state,
                    |state| state.begin_tick(time_ms),
                    |plan| {
                        if let Some((source, now, interval)) = plan {
                            source.tick(now, interval);
                        }
                    },
                );
                state.borrow_mut().update_clock();
            }
        });
        let visibility = Closure::new({
            let weak = Rc::downgrade(&state);
            move |_event: web_sys::Event| {
                let visible = !document().hidden();
                if let Some(state) = weak.upgrade() {
                    let mut state = state.borrow_mut();
                    if state.page_visible != visible {
                        state.page_visible = visible;
                        state.visibility_changed();
                    }
                }
            }
        });
        document()
            .add_event_listener_with_callback(
                "visibilitychange",
                visibility.as_ref().unchecked_ref(),
            )
            .expect("observe the page's visibility");
        {
            let mut state = state.borrow_mut();
            state.tick_closure = Some(tick);
            state.visibility_closure = Some(visibility);
        }
        Self {
            state,
            surface,
            events,
            canvas,
            latest: Arc::new(Mutex::new(None)),
            pending_captures: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Attaches the view's renderer: builds its [`FrameOutlet`], hands
    /// it the binding with the present size and scale, and arms the clock
    /// when the source is driven. A previously attached source is shut down
    /// first.
    pub fn attach<S: nsh_render_core::Renderer>(&self, source: S) {
        self.attach_erased(Arc::new(source));
    }

    /// Attaches a source the host already holds type-erased: one registered
    /// instance serves every view of its name, as on the native hosts.
    pub fn attach_erased(&self, source: Arc<dyn nsh_render_core::Renderer>) {
        let driven = source.clock() == FrameClock::Driven;
        // The sink owns the release ledger's other end: a delivery dropped
        // here is the release a pushing source waits on, and the gate drops
        // a frame from a superseded generation before it can reach the
        // surface.
        let alive = Arc::new(AtomicBool::new(true));
        // The granted alpha mode decides how the pixels reach the PNG: a
        // premultiplied source's pixels are un-premultiplied so the browser
        // composites the transparent viewport over the page instead of
        // darkening it, and an opaque source's alpha is forced opaque.
        let alpha = source.capabilities().alpha;
        let sink = gated_frame_sink(Arc::clone(&alive), {
            let surface = Arc::clone(&self.surface);
            let events = Arc::clone(&self.events);
            let latest = Arc::clone(&self.latest);
            let pending_captures = Arc::clone(&self.pending_captures);
            move |delivery| {
                let serial = delivery.serial();
                #[allow(irrefutable_let_patterns)]
                if let Frame::Readback(frame) = &delivery.frame {
                    match png_bytes_with_alpha(
                        frame.size.width,
                        frame.size.height,
                        &frame.pixels,
                        alpha,
                    ) {
                        Ok(png) => {
                            // A capture answers with the PNG of the frame
                            // that is on screen now.
                            *latest.lock().unwrap_or_else(|e| e.into_inner()) = Some(LatestPng {
                                png: png.clone(),
                                size: frame.size,
                            });
                            surface(PresentedFrame {
                                png: png.clone(),
                                size: frame.size,
                                serial,
                            });
                            // Captures queued before the first frame are
                            // answered by this one, in request order.
                            let waiting: Vec<CaptureCommand> = pending_captures
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .drain(..)
                                .collect();
                            for command in waiting {
                                answer_capture(&events, command, frame.size, &png);
                            }
                        }
                        Err(error) => events(RenderEvent::Error(error)),
                    }
                }
            }
        });
        let mut state = self.state.borrow_mut();
        if let Some(previous) = state.attach.take() {
            previous.alive.store(false, Ordering::Release);
            previous.attached.view.shutdown();
        }
        // Stage 2: with a canvas the host owns the target the source draws
        // into. The pool picks its backing from the source's capabilities —
        // a WebGPU canvas for a GPU source, a 2D canvas for a CPU source —
        // and reports `frameStats` only for a source that does not.
        let pool = self.canvas.as_ref().and_then(|canvas| {
            WebTargetPool::new(
                canvas.clone(),
                source.capabilities(),
                state.physical,
                Arc::clone(&self.events),
                !source.reports_frame_stats(),
                state.render_scale as f32,
            )
        });
        let targets: Option<Arc<dyn nsh_render_core::Targets>> = pool
            .as_ref()
            .map(|pool| Arc::new(pool.clone()) as Arc<dyn nsh_render_core::Targets>);
        let binding = ViewBinding {
            // The outlet's credits are the depth of the pool the runtime
            // builds, so a pushing source's backpressure matches it.
            outlet: FrameOutlet::with_credits(sink, source.outlet_credits()),
            events: Arc::clone(&self.events),
            size: state.physical,
            scale: state.effective_scale(),
            targets,
        };
        let attached = source.attach(binding);
        // The binding carries the effective factor; the raw render scale is
        // reported separately for statistics.
        attached.view.set_render_scale(state.render_scale as f32);
        // Sources start visible; only a hide is ever reported.
        if !state.visible() {
            state.reported_visible = false;
            attached.view.set_visible(false);
        }
        state.attach = Some(Attach {
            source,
            attached,
            alive,
            driven,
            pool,
        });
        state.update_clock();
    }

    /// Forwards one ordered update to the attached view's update channel;
    /// dropped when the source asked for none, as on the native hosts.
    pub fn update(&self, update: RenderUpdate) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach
            && let Some(updates) = &attach.attached.updates
        {
            updates(update);
        }
    }

    /// Reports the view's CSS size; the physical extent derives from it and
    /// the scale factor.
    pub fn resize(&self, css_width: f64, css_height: f64) {
        let mut state = self.state.borrow_mut();
        state.css_width = css_width;
        state.css_height = css_height;
        state.apply_size();
    }

    /// Reports the logical-to-physical scale factor
    /// (`window.devicePixelRatio` by default).
    pub fn set_scale_factor(&self, scale: f64) {
        let mut state = self.state.borrow_mut();
        state.scale = scale;
        state.apply_size();
        let effective = state.effective_scale();
        if let Some(attach) = &state.attach {
            attach.attached.view.set_scale_factor(effective);
        }
    }

    /// Reports the viewport's render scale (`None`: native resolution). The
    /// physical extent and the effective factor both fold it in, so a
    /// logical pick still lands on the texel that was drawn there.
    pub fn set_render_scale(&self, scale: Option<f32>) {
        let mut state = self.state.borrow_mut();
        let render_scale = f64::from(nsh_render_component::control::render_scale(scale));
        if state.render_scale == render_scale {
            return;
        }
        state.render_scale = render_scale;
        state.apply_size();
        let effective = state.effective_scale();
        if let Some(attach) = &state.attach {
            if let Some(pool) = &attach.pool {
                pool.set_render_scale(render_scale as f32);
            }
            attach.attached.view.set_scale_factor(effective);
            attach.attached.view.set_render_scale(render_scale as f32);
        }
    }

    /// Reports whether the element intersects the page (the host's part of
    /// visibility; the page's own visibility is tracked internally).
    pub fn set_intersecting(&self, intersecting: bool) {
        let mut state = self.state.borrow_mut();
        if state.intersecting == intersecting {
            return;
        }
        state.intersecting = intersecting;
        state.visibility_changed();
    }

    /// Forwards continuous-production mode to the source.
    pub fn set_continuous(&self, continuous: bool) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach {
            attach.attached.view.set_continuous(continuous);
        }
    }

    /// Forwards a reset to the source's control channel (the presenter has
    /// no queue of its own: the source's `ViewHandle` is the one place the
    /// reset lands).
    pub fn reset(&self) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach {
            attach.attached.view.reset();
        }
    }

    /// Forwards a recovery request to the source's control channel.
    pub fn recover(&self) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach {
            attach.attached.view.recover();
        }
    }

    /// Forwards the frame-rate cap to the source; the driven clock skips
    /// too-early ticks against the source's aggregate cap.
    pub fn set_frame_rate(&self, rate: Option<u32>) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach {
            attach.attached.view.set_frame_rate(rate);
        }
    }

    /// Answers one capture from the newest presented frame.
    ///
    /// The browser has no filesystem, so `path` is ignored and the PNG
    /// travels as base64 bytes in `captureReady`. A viewport that has not
    /// presented a frame yet queues the request: the next presented frame
    /// answers it, so a capture replayed during `start()` is not lost.
    pub fn capture(&self, command: CaptureCommand) {
        // Stage 2: the canvas holds the pixels, so a capture waits for the
        // surface's next frame. A GPU canvas copies its swap-chain texture
        // in the runtime; a CPU canvas encodes the buffer it is about to
        // write. Either way, request a frame so a paused or on-demand
        // viewport still produces one.
        {
            let state = self.state.borrow();
            if let Some(attach) = &state.attach
                && let Some(pool) = &attach.pool
            {
                queue_capture(pool.surface_id(), command);
                attach.attached.view.request_frame();
                return;
            }
        }
        let latest = self
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match latest {
            Some(latest) => answer_capture(&self.events, command, latest.size, &latest.png),
            None => {
                // A queued capture waits on the next presented frame: ask
                // the source for one when a view is attached, so a clean or
                // paused on-demand viewport still produces it.
                if let Some(attach) = &self.state.borrow().attach {
                    attach.attached.view.request_frame();
                }
                self.pending_captures
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(command);
            }
        }
    }

    /// Reports one event through the host's sink (a malformed capture
    /// command, say).
    pub fn report(&self, event: RenderEvent) {
        (self.events)(event);
    }

    /// Detaches the view: stops the clock, removes the page-visibility
    /// listener and shuts the source's view down without joining anything
    /// on this thread.
    pub fn shutdown(&self) {
        let mut state = self.state.borrow_mut();
        state.cancel_clock();
        state.tick_closure = None;
        if let Some(closure) = state.visibility_closure.take() {
            let _ = document().remove_event_listener_with_callback(
                "visibilitychange",
                closure.as_ref().unchecked_ref(),
            );
        }
        if let Some(attach) = state.attach.take() {
            attach.alive.store(false, Ordering::Release);
            attach.attached.view.shutdown();
        }
    }
}

impl Drop for WebPresenter {
    fn drop(&mut self) {
        self.shutdown();
    }
}
