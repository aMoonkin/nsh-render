//! The web presenter: the host side of the frame-source interface.
//!
//! This is the web's counterpart of the macOS and Windows hosts, written
//! against `nsh-render-core` alone: frames in, screen out. It attaches one
//! [`FrameSource`] per view, owns the driven clock on
//! `requestAnimationFrame` (armed only while the view is visible and
//! non-empty), presents [`Frame::Readback`] frames as PNG data URLs on the
//! component's surface, forwards visibility, size, scale, the frame-rate
//! cap and shutdown to the source's [`SourceView`], and reports statistics
//! and events through the same [`EventSink`] the native hosts use.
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

use nsh_render_core::{
    AttachedView, EventSink, Frame, FrameClock, FrameGate, FrameOutlet, FrameSink, PhysicalSize,
    RenderError, RenderEvent, RenderUpdate, ViewBinding,
};
use wasm_bindgen::{JsCast, closure::Closure};

/// One frame the presenter encoded for the component's surface.
pub struct PresentedFrame {
    /// The frame as a `data:image/png;base64,` URL, ready for `<img>`.
    pub png: String,
    /// The frame's physical extent.
    pub size: PhysicalSize,
    /// The delivery serial the view's [`FrameOutlet`] stamped.
    pub serial: u64,
}

/// Where the presenter hands frames: the component's surface.
pub type WebSurface = Arc<dyn Fn(PresentedFrame) + Send + Sync + 'static>;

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
    source: Arc<dyn nsh_render_core::FrameSource>,
    attached: AttachedView,
    /// The flag the sink drops deliveries on after shutdown.
    alive: Arc<AtomicBool>,
    /// Whether the host ticks this source (only a driven source is armed).
    driven: bool,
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
    /// The physical target extent derived from the CSS size and scale.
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

    /// The rAF callback fired: tick the source with the animation frame's
    /// timestamp (seconds) and the observed interval, then re-arm. A
    /// frame-rate cap skips too-early ticks instead of re-arming at a lower
    /// rate: rAF has no rate control, so the cap is enforced by skipping —
    /// the web counterpart of macOS re-arming its display link.
    fn tick(&mut self, time_ms: f64) {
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
        if !capped_early {
            let interval = self
                .last_tick_ms
                .map_or(1.0 / 60.0, |last| (now - last / 1000.0).max(0.0));
            self.last_tick_ms = Some(time_ms);
            if let Some(attach) = &self.attach {
                attach.source.tick(now, interval);
            }
        }
        self.update_clock();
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

    /// Derives the physical extent from the CSS size and scale, reports a
    /// change to the source and re-evaluates the clock (a zero-sized view
    /// disarms it).
    fn apply_size(&mut self) {
        let physical = PhysicalSize::new(
            (self.css_width * self.scale).round() as u32,
            (self.css_height * self.scale).round() as u32,
        );
        if physical == self.physical {
            self.update_clock();
            return;
        }
        self.physical = physical;
        if let Some(attach) = &self.attach {
            attach.attached.view.resize(physical);
        }
        self.update_clock();
    }
}

/// The web presenter: one view's host-side end of the frame-source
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
}

impl WebPresenter {
    /// Creates the presenter: registers the page-visibility listener and
    /// primes the scale factor from `window.devicePixelRatio`. `surface`
    /// receives the frames ready for the component; `events` is the same
    /// sink the native hosts forward statistics and errors through.
    pub fn new(surface: WebSurface, events: EventSink) -> Self {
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
            physical: PhysicalSize::default(),
        }));
        let tick = Closure::new({
            let weak = Rc::downgrade(&state);
            move |time_ms: f64| {
                if let Some(state) = weak.upgrade() {
                    state.borrow_mut().tick(time_ms);
                }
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
        }
    }

    /// Attaches the view's frame source: builds its [`FrameOutlet`], hands
    /// it the binding with the present size and scale, and arms the clock
    /// when the source is driven. A previously attached source is shut down
    /// first.
    pub fn attach<S: nsh_render_core::FrameSource>(&self, source: S) {
        let source = Arc::new(source);
        let driven = source.clock() == FrameClock::Driven;
        // The sink owns the release ledger's other end: a delivery dropped
        // here is the release a pushing source waits on, and the gate drops
        // a frame from a superseded generation before it can reach the
        // surface.
        let alive = Arc::new(AtomicBool::new(true));
        let sink: FrameSink = {
            let alive = Arc::clone(&alive);
            let gate = Arc::new(Mutex::new(FrameGate::default()));
            let surface = Arc::clone(&self.surface);
            let events = Arc::clone(&self.events);
            Arc::new(move |delivery| {
                if !alive.load(Ordering::Acquire) {
                    return;
                }
                let serial = delivery.serial();
                let generation = delivery.generation();
                let accept = gate
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .accept(serial, generation);
                if !accept {
                    return;
                }
                #[allow(irrefutable_let_patterns)]
                if let Frame::Readback(frame) = &delivery.frame {
                    match png_data_url(frame.size.width, frame.size.height, &frame.pixels) {
                        Ok(png) => surface(PresentedFrame {
                            png,
                            size: frame.size,
                            serial,
                        }),
                        Err(error) => events(RenderEvent::Error(error)),
                    }
                }
            })
        };
        let mut state = self.state.borrow_mut();
        if let Some(previous) = state.attach.take() {
            previous.alive.store(false, Ordering::Release);
            previous.attached.view.shutdown();
        }
        let binding = ViewBinding {
            outlet: FrameOutlet::new(sink),
            events: Arc::clone(&self.events),
            size: state.physical,
            scale: state.scale as f32,
        };
        let attached = source.attach(binding);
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
        if let Some(attach) = &state.attach {
            attach.attached.view.set_scale_factor(scale as f32);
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

    /// Forwards the frame-rate cap to the source; the driven clock skips
    /// too-early ticks against the source's aggregate cap.
    pub fn set_frame_rate(&self, rate: Option<u32>) {
        let state = self.state.borrow();
        if let Some(attach) = &state.attach {
            attach.attached.view.set_frame_rate(rate);
        }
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

/// Encodes tightly packed RGBA8 pixels as a `data:image/png;base64,` URL.
pub fn png_data_url(width: u32, height: u32, rgba: &[u8]) -> Result<String, RenderError> {
    let expected = (width * height * 4) as usize;
    if rgba.len() != expected {
        return Err(RenderError::invalid(format!(
            "expected {expected} RGBA8 bytes for {width}x{height}, got {}",
            rgba.len()
        )));
    }
    let mut encoded = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
        writer
            .write_image_data(rgba)
            .map_err(|error| RenderError::invalid(format!("cannot encode the frame: {error}")))?;
    }
    Ok(nsh_core::platform::clipboard::data_uri(
        "image/png",
        &encoded,
    ))
}
