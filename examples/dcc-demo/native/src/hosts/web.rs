//! The web presentation of the DCC viewport: a Rust class TSX drives once
//! per animation frame. `nsh-render-web` owns the WebGPU device, the
//! offscreen target and the readback; the scene is the same neutral
//! `scene::Scene` the native path registers, drawn through
//! `WebRenderHost::render_scene`. Off WebAssembly the class registers but
//! only reports that it renders nowhere else.

use std::sync::Arc;

use nsh_core::prelude::*;
#[cfg(target_arch = "wasm32")]
use nsh_render::PhysicalSize;
use nsh_render::{
    Modifiers, PointerButton, PointerInput, PointerPhase, RenderInput, RenderUpdate,
    scene::Scene as _,
};
use serde_json::json;

use crate::protocol::{
    BUTTON_MIDDLE, BUTTON_RIGHT, COMMAND_RESET_CAMERA, PHASE_DOWN, PHASE_MOVE, PROP_SHADING,
    PROP_TURNTABLE,
};
use crate::scene::{Picking, Scene};

/// One rendered frame and the scene's status, as `<Image>`'s `src` and the
/// panel consume them.
#[derive(JsObject)]
pub struct WebFrame {
    /// The frame as a `data:image/png;base64,` URL.
    pub png: String,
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

/// The web host: a Rust class TSX keeps one of per `<Canvas>` and drives
/// once per animation frame. Its pointer and property methods mirror the
/// native viewport's protocol.
#[class]
pub struct WebHost {
    scene: Scene,
    #[cfg(target_arch = "wasm32")]
    host: Option<nsh_render::web::WebRenderHost>,
    /// Whether the cube is selected. The web pointer protocol carries
    /// deltas rather than absolute positions, so this host keeps the
    /// demo's placeholder selection instead of ray-testing the scene.
    selected: bool,
    serial: u32,
    last_frame: Option<f64>,
}

#[class]
impl WebHost {
    /// A viewport with the demo's default camera; the WebGPU device is
    /// requested by the first `render`. The web host picks locally: its
    /// pointer protocol carries deltas rather than positions, so no runtime
    /// id pass can be asked about a click position.
    pub fn new() -> Self {
        Self {
            scene: Scene::new(Picking::Local),
            #[cfg(target_arch = "wasm32")]
            host: None,
            selected: false,
            serial: 0,
            last_frame: None,
        }
    }

    /// Renders one frame of `width` × `height` pixels at `time`
    /// milliseconds (the animation frame's timestamp); resolves with the
    /// PNG data URL and the scene's status. Rejects with
    /// `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` off the web runtime or without
    /// WebGPU.
    pub async fn render(
        this: Instance<Self>,
        width: f64,
        height: f64,
        time: f64,
    ) -> Result<WebFrame, String> {
        #[cfg(target_arch = "wasm32")]
        {
            render_frame(this, width, height, time).await
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = (this, width, height, time);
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
        self.apply_update(RenderUpdate::Input(RenderInput::Pointer(input)));
    }

    /// Zoom input, in wheel points, as the native path receives scrolls (a
    /// pinch reports its ratio as wheel points).
    pub fn scroll(&mut self, dy: f64) {
        self.apply_update(RenderUpdate::Input(RenderInput::Scroll {
            position: [0.0, 0.0],
            delta: [0.0, dy as f32],
            precise: true,
            modifiers: Modifiers::default(),
        }));
    }

    /// Starts or pauses the turntable.
    pub fn set_turntable(&mut self, on: bool) {
        self.apply_update(RenderUpdate::Prop {
            name: Arc::from(PROP_TURNTABLE),
            value: Some(json!(on)),
        });
    }

    /// Switches between `"material"` and `"normals"` shading.
    pub fn set_shading(&mut self, shading: String) {
        self.apply_update(RenderUpdate::Prop {
            name: Arc::from(PROP_SHADING),
            value: Some(json!(shading)),
        });
    }

    /// Resets the camera to its default, as the panel's command does on the
    /// native path.
    pub fn reset_camera(&mut self) {
        self.apply_update(RenderUpdate::Command {
            name: Arc::from(COMMAND_RESET_CAMERA),
            args: json!({}),
        });
    }

    // Applies one update to the scene. The web pointer protocol reports no
    // absolute position, so a resolved click keeps the placeholder
    // selection instead of picking through the scene.
    fn apply_update(&mut self, update: RenderUpdate) {
        if let Err(error) = self.scene.update(update) {
            log::warn!("the scene rejected an update: {error}");
        }
        if self.scene.take_click().is_some() {
            self.selected = true;
        }
        // The web status reads the camera from the scene; the events
        // themselves are for a host with an event sink.
        let _ = self.scene.take_events();
    }
}

#[cfg(target_arch = "wasm32")]
async fn render_frame(
    this: Instance<WebHost>,
    width: f64,
    height: f64,
    time: f64,
) -> Result<WebFrame, String> {
    if this.with(|viewport| viewport.host.is_none()) {
        let host = nsh_render::web::WebRenderHost::request()
            .await
            .map_err(|error| error.to_string())?;
        this.with_mut(|viewport| viewport.host = Some(host));
    }
    let dt = this.with_mut(|viewport| {
        viewport
            .last_frame
            .replace(time)
            .map_or(0.0, |previous| ((time - previous) / 1000.0).min(0.1) as f32)
    });
    let size = PhysicalSize::new(width.max(1.0) as u32, height.max(1.0) as u32);
    let pending = this
        .with_mut(|viewport| {
            viewport.scene.advance(dt);
            let host = viewport
                .host
                .as_mut()
                .expect("the host was requested above");
            let pending = host.render_scene(size, &mut viewport.scene);
            // The status reads the camera; the queued events belong to a
            // host with an event sink.
            let _ = viewport.scene.take_events();
            pending
        })
        .map_err(|error| error.to_string())?;
    let pixels = pending.await.map_err(|error| error.to_string())?;
    let png = nsh_render::web::png_data_url(size.width, size.height, &pixels)
        .map_err(|error| error.to_string())?;
    Ok(this.with_mut(|viewport| {
        viewport.serial += 1;
        let (yaw, pitch, distance) = viewport.scene.camera();
        WebFrame {
            png,
            width: size.width,
            height: size.height,
            yaw: f64::from(yaw),
            pitch: f64::from(pitch),
            distance: f64::from(distance),
            selected: viewport.selected,
            backend: format!("{:?}", viewport.host.as_ref().unwrap().backend()),
            serial: viewport.serial,
        }
    }))
}
