//! The web presentation of the DCC viewport: a Rust class TSX keeps one of
//! per `<Image>` and registers the frame and error callbacks on. The class
//! is wiring only: it builds the scene, hands it to `nsh-render-web`'s
//! runtime through `RuntimeSource` and attaches the source to the
//! presenter — the host side of the renderer interface, exactly as the
//! macOS and Windows hosts drive theirs. The presenter owns the driven
//! clock and the PNG presentation; the class only reports the view's size,
//! intersection and continuous mode and forwards the ordered updates. Off
//! WebAssembly the class registers but only reports that it renders nowhere
//! else.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use nsh_core::prelude::*;
#[cfg(not(target_arch = "wasm32"))]
use nsh_render::scene::Scene as _;
use nsh_render::{Modifiers, PointerButton, PointerInput, PointerPhase, RenderInput, RenderUpdate};
use serde_json::json;

#[cfg(target_arch = "wasm32")]
use nsh_core::element::CallbackArgs;
#[cfg(target_arch = "wasm32")]
use nsh_render::{
    DEFAULT_UPDATE_CAPACITY, EventSink, RenderEvent, RuntimeSource, SourceCapabilities,
};

use crate::protocol::{
    BUTTON_MIDDLE, BUTTON_RIGHT, COMMAND_RESET_CAMERA, PHASE_DOWN, PHASE_MOVE, PROP_SHADING,
    PROP_TURNTABLE,
};
use crate::scene::{CLICK_DRAG_THRESHOLD, Picking, Scene};

/// One rendered frame and the scene's status, as `<Image>`'s `src` and the
/// panel consume them.
#[derive(JsObject)]
pub struct WebFrame {
    /// The frame as PNG bytes; the view makes a `Blob` URL from them.
    pub png: Vec<u8>,
    /// The frame's pixel size.
    pub width: u32,
    /// The frame's pixel height.
    pub height: u32,
    /// The camera's yaw, in radians.
    pub yaw: f64,
    /// The camera's pitch, in radians.
    pub pitch: f64,
    /// The camera's distance from the cube.
    pub distance: f64,
    /// Whether the cube is selected (a click sets this host's placeholder
    /// selection).
    pub selected: bool,
    /// The rendering backend, once the device answered (`"BrowserWebGpu"`).
    pub backend: String,
    /// The frames rendered so far.
    pub serial: u32,
}

/// The view state TS reports before `start` attaches the source; it is
/// applied to the presenter on attach.
struct ViewState {
    css_width: f64,
    css_height: f64,
    scale: Option<f64>,
    intersecting: bool,
    continuous: bool,
}

impl Default for ViewState {
    fn default() -> Self {
        Self {
            css_width: 0.0,
            css_height: 0.0,
            scale: None,
            intersecting: true,
            continuous: true,
        }
    }
}

/// The web host: a Rust class TSX keeps one of per `<Image>`. Its pointer
/// and property methods mirror the native viewport's protocol; rendering
/// starts with `start` and frames arrive through the `onFrame` callback.
#[class]
pub struct WebHost {
    /// The scene, shared with the render worker the presenter drives: the
    /// class reads its camera for the status line and the worker owns the
    /// updates and the frames.
    scene: Arc<Mutex<Scene>>,
    #[cfg(target_arch = "wasm32")]
    presenter: Option<nsh_render::web::WebPresenter>,
    /// The frame callback TS registered; the presenter's surface posts to
    /// it on web.
    on_frame: Option<Callback<WebFrame>>,
    /// The error callback TS registered; the presenter's event sink posts
    /// to it on web.
    on_error: Option<Callback<String>>,
    /// Whether the cube is selected. The web pointer protocol carries
    /// deltas rather than absolute positions, so this host keeps the
    /// demo's placeholder selection instead of ray-testing the scene. It
    /// is tracked from the presses below because updates now reach the
    /// scene asynchronously, with no click to read back synchronously.
    selected: Arc<AtomicBool>,
    /// The left press's accumulated drag distance, until it promotes to an
    /// orbit: the scene camera's `release` semantics, mirrored for the
    /// placeholder selection.
    press_moved: Option<f32>,
    /// Updates queued before the source attaches, replayed on attach —
    /// the web counterpart of the Windows host's pre-spawn queue.
    pending: Vec<RenderUpdate>,
    /// The reported view state, applied to the presenter on attach.
    view: ViewState,
    /// Whether `start` already ran.
    started: bool,
}

#[class]
impl WebHost {
    /// A viewport with the demo's default camera; the WebGPU device is
    /// requested by `start`. The web host picks locally: its pointer
    /// protocol carries deltas rather than positions, so no runtime id pass
    /// can be asked about a click position.
    pub fn new() -> Self {
        Self {
            scene: Arc::new(Mutex::new(Scene::new(Picking::Local))),
            #[cfg(target_arch = "wasm32")]
            presenter: None,
            on_frame: None,
            on_error: None,
            selected: Arc::new(AtomicBool::new(false)),
            press_moved: None,
            pending: Vec::new(),
            view: ViewState::default(),
            started: false,
        }
    }

    /// Registers the frame callback: every presented frame arrives as one
    /// `WebFrame` — the PNG data URL for `<Image>` and the status values
    /// the panel shows.
    pub fn on_frame(&mut self, #[args(frame)] callback: Callback<WebFrame>) {
        self.on_frame = Some(callback);
    }

    /// Registers the error callback: the render errors the native hosts
    /// report through their `onError` event arrive here as strings.
    pub fn on_error(&mut self, #[args(message)] callback: Callback<String>) {
        self.on_error = Some(callback);
    }

    /// Starts the viewport: requests the WebGPU device, wraps the scene in
    /// the runtime and attaches it to the presenter through
    /// `RuntimeSource`, exactly as macOS and Windows hand their scenes to
    /// the wgpu runtime; the presenter's driven clock then renders. The
    /// queued updates and the reported view state apply on attach. Rejects
    /// with `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` off the web runtime or
    /// without WebGPU.
    pub async fn start(this: Instance<Self>) -> Result<(), String> {
        #[cfg(target_arch = "wasm32")]
        {
            start_wasm(this).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = this;
            Err(nsh_render::RenderError::unavailable(
                "the web viewport renders only in the web runtime",
            )
            .to_string())
        }
    }

    /// Pointer input: `"down"`, `"move"` (with the drag's delta in points)
    /// or `"up"`, and the button dragging (`"left"`, `"right"` or
    /// `"middle"`), as the desktop hosts report them: the left button
    /// orbits, the other two pan. The web host has no native event
    /// forwarding — every transition is synthesized here, with no
    /// modifiers, the mouse pointer and device, no pressure or tilt — so a
    /// left drag promotes to an orbit and a click keeps the placeholder
    /// selection, exactly what a desktop's plain left button produces.
    pub fn pointer(&mut self, phase: String, dx: f64, dy: f64, button: String) {
        // The placeholder selection tracks the press here, mirroring the
        // scene camera's `release` semantics: a plain left press released
        // in place selects; dragged past the threshold it promotes to an
        // orbit.
        let left = !matches!(button.as_str(), BUTTON_RIGHT | BUTTON_MIDDLE);
        match phase.as_str() {
            PHASE_DOWN => self.press_moved = left.then_some(0.0),
            PHASE_MOVE => {
                if let Some(moved) = &mut self.press_moved {
                    *moved += dx.hypot(dy) as f32;
                    if *moved > CLICK_DRAG_THRESHOLD {
                        self.press_moved = None;
                    }
                }
            }
            _ => {
                if left && self.press_moved.take().is_some() {
                    self.selected.store(true, Ordering::Release);
                }
            }
        }
        let phase = match phase.as_str() {
            PHASE_DOWN => PointerPhase::Down,
            PHASE_MOVE => PointerPhase::Move,
            _ => PointerPhase::Up,
        };
        let button = match button.as_str() {
            BUTTON_RIGHT => PointerButton::Right,
            BUTTON_MIDDLE => PointerButton::Middle,
            _ => PointerButton::Left,
        };
        let mut input = PointerInput::new(phase, [0.0, 0.0]);
        input.delta = [dx as f32, dy as f32];
        if matches!(phase, PointerPhase::Down | PointerPhase::Up) {
            input.button = Some(button);
        }
        if !matches!(phase, PointerPhase::Up) {
            input.buttons.insert(button);
        }
        self.send_update(RenderUpdate::Input(RenderInput::Pointer(input)));
    }

    /// Zoom input, in wheel points, as the native path receives scrolls (a
    /// pinch reports its ratio as wheel points).
    pub fn scroll(&mut self, dy: f64) {
        self.send_update(RenderUpdate::Input(RenderInput::Scroll {
            position: [0.0, 0.0],
            delta: [0.0, dy as f32],
            precise: true,
            modifiers: Modifiers::default(),
        }));
    }

    /// Starts or pauses the turntable. A running turntable is continuous
    /// production; a paused one renders only when the view is dirty.
    pub fn set_turntable(&mut self, on: bool) {
        self.view.continuous = on;
        #[cfg(target_arch = "wasm32")]
        if let Some(presenter) = &self.presenter {
            presenter.set_continuous(on);
        }
        self.send_update(RenderUpdate::Prop {
            name: Arc::from(PROP_TURNTABLE),
            value: Some(json!(on)),
        });
    }

    /// Switches between `"material"` and `"normals"` shading.
    pub fn set_shading(&mut self, shading: String) {
        self.send_update(RenderUpdate::Prop {
            name: Arc::from(PROP_SHADING),
            value: Some(json!(shading)),
        });
    }

    /// Resets the camera to its default, as the panel's command does on the
    /// native path.
    pub fn reset_camera(&mut self) {
        self.send_update(RenderUpdate::Command {
            name: Arc::from(COMMAND_RESET_CAMERA),
            args: json!({}),
        });
    }

    /// Reports the viewport's CSS size and scale factor. The presenter
    /// derives the physical target from them; sizes under two CSS pixels
    /// render nothing, as the old animation-frame loop skipped them.
    pub fn resize(&mut self, width: f64, height: f64, scale: f64) {
        self.view.css_width = width;
        self.view.css_height = height;
        self.view.scale = Some(scale);
        #[cfg(target_arch = "wasm32")]
        if let Some(presenter) = &self.presenter {
            presenter.set_scale_factor(scale);
            let (width, height) = renderable_css(width, height);
            presenter.resize(width, height);
        }
    }

    /// Reports whether the element intersects the page (the host's part of
    /// visibility; the presenter tracks the page's own visibility itself).
    pub fn set_intersecting(&mut self, intersecting: bool) {
        self.view.intersecting = intersecting;
        #[cfg(target_arch = "wasm32")]
        if let Some(presenter) = &self.presenter {
            presenter.set_intersecting(intersecting);
        }
    }

    /// Applies one ordered update to the scene. On web it goes to the
    /// attached source's update channel (or queues until it attaches); off
    /// web it applies directly, as the old host did.
    #[cfg(target_arch = "wasm32")]
    fn send_update(&mut self, update: RenderUpdate) {
        if let Some(presenter) = &self.presenter {
            presenter.update(update);
        } else if self.pending.len() < DEFAULT_UPDATE_CAPACITY {
            self.pending.push(update);
        } else {
            log::warn!("the pre-attach update queue is full; the update was dropped");
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn send_update(&mut self, update: RenderUpdate) {
        let mut scene = self.scene.lock().unwrap_or_else(|error| error.into_inner());
        if let Err(error) = scene.update(update) {
            log::warn!("the scene rejected an update: {error}");
        }
        if scene.take_click().is_some() {
            self.selected.store(true, Ordering::Release);
        }
        // The web status reads the camera from the scene; the events
        // themselves are for a host with an event sink.
        let _ = scene.take_events();
    }
}

/// The CSS size the presenter should render: sizes under two CSS pixels
/// are reported as empty, as the old animation-frame loop skipped them.
#[cfg(target_arch = "wasm32")]
fn renderable_css(width: f64, height: f64) -> (f64, f64) {
    if width < 2.0 || height < 2.0 {
        (0.0, 0.0)
    } else {
        (width, height)
    }
}

/// A JS callback the presenter's thread-safe sink may hold.
///
/// SAFETY: WebAssembly here is single-threaded: the callback only ever
/// posts from the browser's one thread, so wrapping it is sound; the macOS
/// host marks its main-thread presenter the same way.
#[cfg(target_arch = "wasm32")]
struct SendCallback<A>(Option<Callback<A>>);

// SAFETY: documented on the type.
#[cfg(target_arch = "wasm32")]
unsafe impl<A> Send for SendCallback<A> {}
// SAFETY: documented on the type.
#[cfg(target_arch = "wasm32")]
unsafe impl<A> Sync for SendCallback<A> {}

#[cfg(target_arch = "wasm32")]
impl<A: CallbackArgs + 'static> SendCallback<A> {
    fn post(&self, args: A) {
        if let Some(callback) = &self.0 {
            callback.post(args);
        }
    }
}

/// The scene shared between the class and its render worker: the class
/// keeps the status reads (the camera), and hands the runtime a factory
/// for the same instance. Locking is never contended — the browser's one
/// thread runs both — so a plain `Mutex` is the whole sharing story.
#[cfg(target_arch = "wasm32")]
struct SharedScene(Arc<Mutex<Scene>>);

#[cfg(target_arch = "wasm32")]
impl SharedScene {
    fn lock(&self) -> std::sync::MutexGuard<'_, Scene> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(target_arch = "wasm32")]
impl nsh_render::scene::Scene for SharedScene {
    fn update(&mut self, update: RenderUpdate) -> Result<(), nsh_render::RenderError> {
        self.lock().update(update)
    }

    fn frame(
        &mut self,
        view: &nsh_render::View,
        frame: &mut nsh_render::scene::Frame,
    ) -> Result<(), nsh_render::RenderError> {
        self.lock().frame(view, frame)
    }

    fn picked(&mut self, result: nsh_render::PickResult) {
        self.lock().picked(result);
    }

    fn take_events(&mut self) -> Vec<(Arc<str>, nsh_render::JsonValue)> {
        self.lock().take_events()
    }
}

#[cfg(target_arch = "wasm32")]
impl nsh_render::web::WebScene for SharedScene {
    fn advance(&mut self, dt: f32) {
        self.lock().advance(dt);
    }
}

#[cfg(target_arch = "wasm32")]
async fn start_wasm(this: Instance<WebHost>) -> Result<(), String> {
    if this.with(|viewport| viewport.started) {
        return Ok(());
    }
    this.with_mut(|viewport| viewport.started = true);
    let runtime = nsh_render::web::WebSceneRuntime::<SharedScene>::request()
        .await
        .map_err(|error| error.to_string())?;
    let backend = format!("{:?}", runtime.backend());
    let (scene, selected, on_frame, on_error, view) = this.with(|viewport| {
        (
            viewport.scene.clone(),
            viewport.selected.clone(),
            viewport.on_frame.clone(),
            viewport.on_error.clone(),
            ViewState {
                css_width: viewport.view.css_width,
                css_height: viewport.view.css_height,
                scale: viewport.view.scale,
                intersecting: viewport.view.intersecting,
                continuous: viewport.view.continuous,
            },
        )
    });
    // The scene path reaches the screen through the same seam the native
    // platforms use: a `Runtime` behind `RuntimeSource`, attached to the
    // presenter, which owns the driven clock and the presentation.
    let factory_scene = scene.clone();
    let source = RuntimeSource::new(runtime, SourceCapabilities::readback(), move || {
        SharedScene(factory_scene.clone())
    });
    let surface: nsh_render::web::WebSurface = {
        let on_frame = SendCallback(on_frame);
        Arc::new(move |presented| {
            let (yaw, pitch, distance) = scene
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .camera();
            on_frame.post(WebFrame {
                png: presented.png,
                width: presented.size.width,
                height: presented.size.height,
                yaw: f64::from(yaw),
                pitch: f64::from(pitch),
                distance: f64::from(distance),
                selected: selected.load(Ordering::Acquire),
                backend: backend.clone(),
                serial: presented.serial as u32,
            });
        })
    };
    let events: EventSink = {
        let on_error = SendCallback(on_error);
        Arc::new(move |event| {
            if let RenderEvent::Error(error) = event {
                on_error.post(error.to_string());
            }
            // Statistics and business events: the web status reads the
            // camera from the scene, as before.
        })
    };
    let presenter = nsh_render::web::WebPresenter::new(surface, events);
    presenter.attach(source);
    if let Some(scale) = view.scale {
        presenter.set_scale_factor(scale);
    }
    let (css_width, css_height) = renderable_css(view.css_width, view.css_height);
    presenter.resize(css_width, css_height);
    presenter.set_intersecting(view.intersecting);
    presenter.set_continuous(view.continuous);
    let pending = this.with_mut(|viewport| {
        viewport.presenter = Some(presenter);
        std::mem::take(&mut viewport.pending)
    });
    this.with_mut(|viewport| {
        let presenter = viewport.presenter.as_ref().expect("stored above");
        for update in pending {
            presenter.update(update);
        }
    });
    Ok(())
}
