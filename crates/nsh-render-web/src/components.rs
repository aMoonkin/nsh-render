//! The web component registry and the class TSX mounts.
//!
//! The web runtime has no `#[native_components]` entries: it serves each
//! application crate's one `#[native_module]` UI set, classes included, and
//! TSX reaches it by specifier. This module hangs the source registry on
//! that seam: [`Components`] collects `name -> Renderer` the way the
//! native registries do, `finish` puts the [`RenderHost`] class into the UI
//! set's [`Registry`] and the sources into one module-wide table, and the
//! class builds a [`WebPresenter`] per mounted view from the shared source.
//!
//! The class is the web counterpart of the macOS and Windows hosts: it
//! interprets the same props, forwards the rest as ordered updates, turns
//! the JS `pointer` command into input through the same [`PointerAdapter`]
//! and the `key`/`text`/`focus`/`pinch` commands through the shared
//! keymap, replays a bounded pre-start queue, and reports events
//! through the same [`forward_event`] sink.

use std::{
    cell::RefCell,
    sync::{Arc, Mutex},
};

use nsh_core::element::CallbackArgs;
use nsh_core::prelude::*;
use nsh_render_component::{
    HostProp, PointerAdapter, PreSpawnMessage, PreSpawnQueue, forward_event, keymap,
};
use nsh_render_core::{
    EventSink, JsonValue, RenderError, RenderEvent, RenderInput, RenderUpdate, Renderer,
    protocol::{CaptureCommand, codes, commands},
};
use wasm_bindgen::JsCast;

use crate::presenter::{PresentedFrame, WebPresenter, WebSurface};

/// A source the table holds type-erased: one registered instance serves
/// every view of its name, as on the native hosts.
type RegisteredSource = Arc<dyn Renderer>;

/// The app's registered sources, read by [`RenderHost::new`]. The browser
/// runs one thread, but the source is `Send + Sync` by contract, so a plain
/// mutex is the whole sharing story.
static SOURCES: Mutex<Vec<(Arc<str>, RegisteredSource)>> = Mutex::new(Vec::new());

/// The web counterpart of the native platform registries: the sources an
/// application's `components!` body registers, and the class that mounts
/// them.
///
/// [`Components::finish`] installs the host class and publishes the
/// sources to the class; a duplicate name is a mistake in the app's code
/// and panics at registration, as the native registries' component names
/// do.
pub struct Components {
    sources: RefCell<Vec<(Arc<str>, RegisteredSource)>>,
}

impl Default for Components {
    fn default() -> Self {
        Self::new()
    }
}

impl Components {
    /// An empty registry.
    pub fn new() -> Self {
        Self {
            sources: RefCell::new(Vec::new()),
        }
    }

    /// Registers `source` under `name`.
    ///
    /// # Panics
    ///
    /// When the registry holds `name` already.
    #[track_caller]
    pub fn register_renderer<S: Renderer>(&self, name: &'static str, source: S) {
        self.register_erased(name, Arc::new(source));
    }

    /// [`Self::register_renderer`] for a source the caller already holds
    /// erased.
    #[track_caller]
    pub fn register_erased(&self, name: &'static str, source: RegisteredSource) {
        let mut sources = self.sources.borrow_mut();
        if sources.iter().any(|(registered, _)| &**registered == name) {
            panic!("a renderer is registered as `{name}` already: component names are unique");
        }
        sources.push((Arc::from(name), source));
    }

    /// Installs the host class in `registry` and publishes the sources to
    /// it. The crate's `#[native_module]` reaches this through
    /// `__nsh_render_components_web`.
    ///
    /// # Panics
    ///
    /// When another UI set of the app registered one of the names already.
    #[track_caller]
    pub fn finish(self, registry: &mut Registry) {
        registry.class::<RenderHost>();
        let sources = self.sources.into_inner();
        let mut global = SOURCES.lock().unwrap_or_else(|error| error.into_inner());
        for (name, source) in sources {
            if global.iter().any(|(registered, _)| *registered == name) {
                panic!(
                    "a renderer is registered as `{name}` already: component names are \
                     unique across the app's UI sets"
                );
            }
            global.push((name, source));
        }
    }
}

/// One frame as the component's `<Image>` takes it.
#[derive(JsObject)]
pub struct HostFrame {
    /// The frame as PNG bytes; the component makes a `Blob` URL from them.
    pub png: Vec<u8>,
    /// The frame's pixel width.
    pub width: u32,
    /// The frame's pixel height.
    pub height: u32,
    /// The delivery serial the view's outlet stamped.
    pub serial: u32,
}

/// The TSX-facing host of one registered source: `renderComponent`'s web
/// branch makes one per mounted view.
///
/// Its methods speak the native-component protocol: `setProp` interprets
/// `paused` and `frameRate` and forwards every other prop as an ordered
/// update, `command` forwards a command (and turns `pointer` into input
/// through the shared adapter), `scroll` reports the wheel or a pinch, and
/// `resize` / `setIntersecting` report the view. `start` attaches the
/// source to the presenter; `dispose` (every class's own) drops it, which
/// shuts the view down.
#[class]
pub struct RenderHost {
    /// The registered instance this view attaches.
    source: RegisteredSource,
    /// The presenter, once `start` ran.
    presenter: Option<WebPresenter>,
    /// Messages received before `start` attached the source, replayed in
    /// order then.
    pending: PreSpawnQueue,
    /// The mouse the gesture layer forwarded, as the source hears it.
    pointer: PointerAdapter,
    /// The frame callback TS registered.
    on_frame: Option<Callback<HostFrame>>,
    /// The event callback TS registered; `renderComponent` routes
    /// `frameStats`, `error` and the application's own names from it.
    on_event: Option<Callback<(String, JsonValue)>>,
    /// The CSS size reported so far.
    css_width: f64,
    css_height: f64,
    /// The logical-to-physical scale reported so far; `None` keeps the
    /// presenter's `window.devicePixelRatio` priming.
    scale: Option<f64>,
    /// The render scale reported so far; `None` keeps native resolution.
    render_scale: Option<f32>,
    /// Whether the element intersects the page, as the helper last
    /// reported it.
    intersecting: bool,
    /// The page's `<canvas>` for this viewport, attached before `start`.
    /// Present, the source draws into the canvas instead of handing the
    /// presenter PNG frames.
    canvas: Option<web_sys::HtmlCanvasElement>,
    /// Whether `start` already ran.
    started: bool,
}

#[class]
impl RenderHost {
    /// A host for the source registered as `name`.
    ///
    /// # Errors
    ///
    /// When no source is registered under `name`; the message lists the
    /// registered names.
    pub fn new(name: String) -> Result<Self, String> {
        let source = lookup(&name)?;
        let capacity = source.update_capacity();
        Ok(Self {
            source,
            presenter: None,
            pending: PreSpawnQueue::new(capacity),
            pointer: PointerAdapter::new(),
            on_frame: None,
            on_event: None,
            css_width: 0.0,
            css_height: 0.0,
            scale: None,
            render_scale: None,
            intersecting: true,
            canvas: None,
            started: false,
        })
    }

    /// Registers the frame callback: every presented frame arrives as one
    /// [`HostFrame`], the PNG bytes for the component's `<Image>`.
    pub fn on_frame(&mut self, #[args(frame)] callback: Callback<HostFrame>) {
        self.on_frame = Some(callback);
    }

    /// Registers the event callback: `(name, data)` for every event the
    /// source's sink reports, the payload the native hosts emit.
    pub fn on_event(&mut self, #[args(name, data)] callback: Callback<(String, JsonValue)>) {
        self.on_event = Some(callback);
    }

    /// Resolves the page's `<canvas>` with id `dom_id` and keeps it for
    /// `start`.
    ///
    /// The page's host registers an `nsh-render.surface` component whose
    /// factory creates the canvas and emits `surfaceReady` with its id once
    /// it is in the DOM; the helper calls this before `start`, so the source
    /// attaches with the canvas as its stage 2 target. `false` when `start`
    /// already ran or the element is missing (the helper then keeps the
    /// stage 1 `<Image>` presentation).
    pub fn attach_canvas(&mut self, dom_id: String) -> bool {
        if self.started {
            return false;
        }
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return false;
        };
        let Some(element) = document.get_element_by_id(&dom_id) else {
            return false;
        };
        let Ok(canvas) = element.dyn_into::<web_sys::HtmlCanvasElement>() else {
            return false;
        };
        self.canvas = Some(canvas);
        true
    }

    /// Starts the view: builds the presenter, applies the reported view
    /// state, attaches the shared source and replays the pre-start queue.
    pub fn start(&mut self) {
        if self.started {
            return;
        }
        self.started = true;
        let events: EventSink = {
            let callback = SendCallback(self.on_event.clone());
            forward_event(move |name, data| callback.post((name.to_owned(), data)))
        };
        let surface: WebSurface = {
            let callback = SendCallback(self.on_frame.clone());
            Arc::new(move |presented: PresentedFrame| {
                callback.post(HostFrame {
                    png: presented.png,
                    width: presented.size.width,
                    height: presented.size.height,
                    serial: presented.serial as u32,
                });
            })
        };
        let dropped = self.pending.dropped();
        if dropped > 0 {
            // The view never started while the queue filled: report the
            // episode once, with the same event the source's latch uses.
            events(RenderEvent::Error(RenderError::new(
                codes::QUOTA_EXCEEDED,
                format!("the pre-start render queue dropped {dropped} message(s)"),
            )));
        }
        let presenter = WebPresenter::new(surface, events, self.canvas.clone());
        if let Some(scale) = self.scale {
            presenter.set_scale_factor(scale);
        }
        presenter.set_render_scale(self.render_scale);
        presenter.resize(self.css_width, self.css_height);
        presenter.set_intersecting(self.intersecting);
        presenter.attach_erased(Arc::clone(&self.source));
        for message in self.pending.drain() {
            deliver(&presenter, message);
        }
        self.presenter = Some(presenter);
    }

    /// Sets the component prop `name`: `paused` and `frameRate` reach the
    /// presenter's control plane, and every prop (those two included) is
    /// forwarded as an ordered update, as the native hosts do.
    pub fn set_prop(&mut self, name: String, value: Option<JsonValue>) {
        match HostProp::parse(&name, value.as_ref()) {
            HostProp::Paused(paused) => self.send(PreSpawnMessage::Continuous(!paused)),
            HostProp::FrameRate(rate) => self.send(PreSpawnMessage::FrameRate(rate)),
            HostProp::RenderScale(scale) => {
                self.render_scale = scale;
                self.send(PreSpawnMessage::RenderScale(scale));
            }
            HostProp::Unknown => {}
        }
        self.send(PreSpawnMessage::Update(RenderUpdate::Prop {
            name: name.into(),
            value,
        }));
    }

    /// Runs command `name`: `pointer` is the Windows host's command, turned
    /// into the update channel's pointer input here; every other command is
    /// forwarded unchanged.
    pub fn command(&mut self, name: String, args: JsonValue) {
        // The protocol's own commands are the host's to interpret.
        match name.as_str() {
            commands::RESET => {
                self.send(PreSpawnMessage::Reset);
                return;
            }
            commands::RECOVER => {
                self.send(PreSpawnMessage::Recover);
                return;
            }
            commands::CAPTURE => {
                match CaptureCommand::parse(&args) {
                    Ok(command) => self.send(PreSpawnMessage::Capture(command)),
                    // Before `start` there is no event sink yet; a malformed
                    // command is dropped rather than panicking the class.
                    Err(error) => {
                        if let Some(presenter) = &self.presenter {
                            presenter.report(RenderEvent::Error(error));
                        }
                    }
                }
                return;
            }
            _ => {}
        }
        if name == "pointer" {
            for input in self.pointer.updates(&args) {
                self.send(PreSpawnMessage::Update(RenderUpdate::Input(input)));
            }
            return;
        }
        // Keyboard, text, focus and pinch travel through the same command
        // channel; the shared keymap turns them into the contract's input.
        if keymap::handles(&name) {
            if let Some(input) = keymap::update(&name, &args) {
                self.send(PreSpawnMessage::Update(RenderUpdate::Input(input)));
            }
            return;
        }
        self.send(PreSpawnMessage::Update(RenderUpdate::Command {
            name: name.into(),
            args,
        }));
    }

    /// Reports the wheel at `(x, y)`, by `(dx, dy)` in `precise` points or
    /// line notches, with the modifiers held.
    pub fn scroll(
        &mut self,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
        precise: bool,
        modifiers: Option<JsonValue>,
    ) {
        self.send(PreSpawnMessage::Update(RenderUpdate::Input(
            RenderInput::Scroll {
                position: [x as f32, y as f32],
                delta: [dx as f32, dy as f32],
                precise,
                modifiers: keymap::modifiers(modifiers.as_ref()),
            },
        )));
    }

    /// Reports the view's CSS size and scale; the presenter derives the
    /// physical extent as `round(css * scale)`.
    pub fn resize(&mut self, css_width: f64, css_height: f64, scale: f64) {
        self.css_width = css_width;
        self.css_height = css_height;
        self.scale = Some(scale);
        if let Some(presenter) = &self.presenter {
            presenter.set_scale_factor(scale);
            presenter.resize(css_width, css_height);
        }
    }

    /// Reports whether the element intersects the page (the page's own
    /// visibility is the presenter's).
    pub fn set_intersecting(&mut self, intersecting: bool) {
        self.intersecting = intersecting;
        if let Some(presenter) = &self.presenter {
            presenter.set_intersecting(intersecting);
        }
    }

    /// Sends a source-bound message to the presenter, or queues it for the
    /// pre-start replay.
    fn send(&mut self, message: PreSpawnMessage) {
        match &self.presenter {
            Some(presenter) => deliver(presenter, message),
            None => {
                self.pending.push(message);
            }
        }
    }
}

/// The source registered as `name`, or an error listing the registered
/// names.
fn lookup(name: &str) -> Result<RegisteredSource, String> {
    let sources = SOURCES.lock().unwrap_or_else(|error| error.into_inner());
    let found = sources
        .iter()
        .find(|(registered, _)| &**registered == name)
        .map(|(_, source)| Arc::clone(source));
    if let Some(source) = found {
        return Ok(source);
    }
    let mut names: Vec<&str> = sources.iter().map(|(name, _)| &**name).collect();
    names.sort_unstable();
    if names.is_empty() {
        Err(format!(
            "no render source is registered as `{name}`: the app's UI set registers none"
        ))
    } else {
        Err(format!(
            "no render source is registered as `{name}`; registered sources: {}",
            names.join(", ")
        ))
    }
}

/// Delivers one source-bound message to the attached view: control
/// messages go to the view's control channel, business updates to the
/// view's update channel when the source has one (the presenter drops them
/// otherwise, as on the native hosts).
fn deliver(presenter: &WebPresenter, message: PreSpawnMessage) {
    match message {
        PreSpawnMessage::Update(update) => presenter.update(update),
        PreSpawnMessage::Continuous(continuous) => presenter.set_continuous(continuous),
        PreSpawnMessage::FrameRate(rate) => presenter.set_frame_rate(rate),
        PreSpawnMessage::RenderScale(scale) => presenter.set_render_scale(scale),
        PreSpawnMessage::Reset => presenter.reset(),
        PreSpawnMessage::Recover => presenter.recover(),
        PreSpawnMessage::Capture(command) => presenter.capture(command),
    }
}

/// A JS callback the presenter's thread-safe sink may hold.
///
/// SAFETY: WebAssembly here is single-threaded: the callback only ever
/// posts from the browser's one thread, so wrapping it is sound; the macOS
/// host marks its main-thread presenter the same way.
struct SendCallback<A>(Option<Callback<A>>);

// SAFETY: documented on the type.
unsafe impl<A> Send for SendCallback<A> {}
// SAFETY: documented on the type.
unsafe impl<A> Sync for SendCallback<A> {}

impl<A: CallbackArgs + 'static> SendCallback<A> {
    fn post(&self, args: A) {
        if let Some(callback) = &self.0 {
            callback.post(args);
        }
    }
}
