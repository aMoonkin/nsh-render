//! The web presentation of the DCC viewport: a Rust class TSX drives once
//! per animation frame. `nsh-render-web` owns the WebGPU device, the
//! offscreen target and the readback; the scene is the shared
//! `DccSceneCore`, driven with the same `SceneUpdate` values the macOS
//! native component receives. Off WebAssembly the class registers but only
//! reports that it renders nowhere else.

use std::sync::Arc;

use nsh_core::prelude::*;
#[cfg(target_arch = "wasm32")]
use nsh_render::PhysicalSize;
use nsh_render::{Modifiers, PointerButton, PointerInput, PointerPhase, RenderInput, SceneUpdate};
use serde_json::{Value as JsonValue, json};

use crate::scene::DccSceneCore;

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
    /// Whether the cube is selected (a pointer down selects it through the
    /// scene's placeholder pick on this host).
    pub selected: bool,
    /// The rendering backend, once the device answered (`"BrowserWebGpu"`).
    pub backend: String,
    /// The frames rendered so far.
    pub serial: u32,
}

/// A DCC viewport rendered by WebGPU in the web runtime. TSX keeps one per
/// `<Canvas>` and awaits `render` once per animation frame; the pointer and
/// property methods mirror the macOS native component's protocol.
#[class]
pub struct WebViewport {
    core: DccSceneCore,
    #[cfg(target_arch = "wasm32")]
    host: Option<nsh_render_web::WebRenderHost>,
    /// Whether the cube is selected. Picking stays off on this host — the
    /// web host has no readback service yet (a known follow-up) — so a
    /// pointer down keeps the placeholder selection.
    selected: bool,
    serial: u32,
    last_frame: Option<f64>,
}

#[class]
impl WebViewport {
    /// A viewport with the demo's default camera; the WebGPU device is
    /// requested by the first `render`.
    pub fn new() -> Self {
        Self {
            core: DccSceneCore::new(),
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
            "down" => PointerPhase::Down,
            "move" => PointerPhase::Move,
            _ => PointerPhase::Up,
        };
        let button = match button.as_str() {
            "right" => PointerButton::Right,
            "middle" => PointerButton::Middle,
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
        self.apply_update(SceneUpdate::Input(RenderInput::Pointer(input)));
    }

    /// Zoom input, in wheel points, as the macOS path receives scrolls (a
    /// pinch reports its ratio as wheel points).
    pub fn scroll(&mut self, dy: f64) {
        self.apply_update(SceneUpdate::Input(RenderInput::Scroll {
            position: [0.0, 0.0],
            delta: [0.0, dy as f32],
            precise: true,
            modifiers: Modifiers::default(),
        }));
    }

    /// Starts or pauses the turntable.
    pub fn set_turntable(&mut self, on: bool) {
        self.apply_update(SceneUpdate::Prop {
            name: Arc::from("turntable"),
            value: Some(json!(on)),
        });
    }

    /// Switches between `"material"` and `"normals"` shading.
    pub fn set_shading(&mut self, shading: String) {
        self.apply_update(SceneUpdate::Prop {
            name: Arc::from("shading"),
            value: Some(json!(shading)),
        });
    }

    /// Resets the camera to its default, as the panel's command does on
    /// macOS.
    pub fn reset_camera(&mut self) {
        self.apply_update(SceneUpdate::Command {
            name: Arc::from("resetCamera"),
            args: json!({}),
        });
    }

    // Applies one update to the scene and records the events it emits.
    fn apply_update(&mut self, update: SceneUpdate) {
        let mut events = Vec::new();
        self.core
            .apply(&update, &mut |name, data| events.push((name, data)));
        for (name, data) in events {
            if name == "selectionChanged" {
                self.selected = data
                    .get("ids")
                    .and_then(JsonValue::as_array)
                    .is_some_and(|ids| ids.iter().any(|id| id.as_str() == Some("cube")));
            }
        }
    }
}

#[cfg(target_arch = "wasm32")]
async fn render_frame(
    this: Instance<WebViewport>,
    width: f64,
    height: f64,
    time: f64,
) -> Result<WebFrame, String> {
    if this.with(|viewport| viewport.host.is_none()) {
        let host = nsh_render_web::WebRenderHost::request()
            .await
            .map_err(|error| error.to_string())?;
        this.with_mut(|viewport| -> Result<(), String> {
            let shared = crate::scene::shared_resources(host.device(), host.target_format())
                .map(Arc::new)
                .map_err(|error| error.to_string())?;
            viewport.core.attach(host.device(), shared);
            viewport.host = Some(host);
            Ok(())
        })?;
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
            viewport.core.advance(dt);
            let viewport = &mut *viewport;
            let host = viewport.host.as_mut().unwrap();
            let core = &mut viewport.core;
            host.start_frame(size, |device, queue, view, encoder| {
                core.record(device, queue, view, size, encoder)
            })
        })
        .map_err(|error| error.to_string())?;
    let pixels = pending.await.map_err(|error| error.to_string())?;
    let png = nsh_render_web::png_data_url(size.width, size.height, &pixels)
        .map_err(|error| error.to_string())?;
    Ok(this.with_mut(|viewport| {
        viewport.serial += 1;
        let (yaw, pitch, distance) = viewport.core.camera();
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
