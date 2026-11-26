//! Tests over a headless native host. They are included as
//! `hosts::native::tests` (see `src/hosts/native.rs`) so they can construct
//! the host type without exporting it from the crate.

use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use nsh_render_core::{
    PhysicalSize, PointerButton, PointerInput, PointerPhase, RenderInput, SceneUpdate,
};
use nsh_render_wgpu::{
    EventSink, FrameSink, RenderEvent, WgpuDeviceDomain, WgpuHandle, WgpuOptions,
};
use serde_json::{Value as JsonValue, json};

use super::NativeHost;
use crate::protocol::{
    CUBE, EVENT_CAMERA_CHANGE, EVENT_SELECTION_CHANGED, FIELD_IDS, FIELD_TARGET,
};

/// One headless host over the demo scene: the same worker a native
/// viewport drives on screen, on a device domain with no window, so the
/// id pass, the texel readback and the resulting event are exercised
/// without a presentation target.
struct Rig {
    domain: WgpuDeviceDomain,
    events: Arc<Mutex<Vec<(String, JsonValue)>>>,
    handle: WgpuHandle,
}

impl Rig {
    fn spawn() -> Self {
        let domain = WgpuDeviceDomain::new(WgpuOptions {
            allow_software_adapter: true,
            ..Default::default()
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let frame_sink: FrameSink = Arc::new(|_| {});
        let event_sink: EventSink = {
            let events = events.clone();
            Arc::new(move |event| {
                if let RenderEvent::Business { name, data } = event {
                    events
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .push((name.to_string(), data));
                }
            })
        };
        let handle = domain.spawn(NativeHost::default(), frame_sink, event_sink);
        handle.resize(PhysicalSize::new(320, 240));
        Self {
            domain,
            events,
            handle,
        }
    }

    /// The latest `selectionChanged` ids, if one arrived.
    fn selection(&self) -> Option<JsonValue> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .rev()
            .find(|(name, _)| name == EVENT_SELECTION_CHANGED)
            .map(|(_, data)| data[FIELD_IDS].clone())
    }

    /// The latest `cameraChange`, if one arrived.
    fn camera(&self) -> Option<JsonValue> {
        self.events
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .rev()
            .find(|(name, _)| name == EVENT_CAMERA_CHANGE)
            .map(|(_, data)| data.clone())
    }

    /// Sends one input and ticks the worker until `expect` holds for
    /// the events it causes (the update marks the worker dirty, so
    /// the frames follow without `set_continuous`).
    fn until(&self, updates: &[SceneUpdate], expect: impl Fn(&Rig) -> bool, what: &str) {
        for update in updates {
            self.handle.update(update.clone());
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut now = 0.0_f64;
        while Instant::now() < deadline {
            now += 1.0 / 60.0;
            self.domain.tick(now, 1.0 / 60.0);
            thread::sleep(Duration::from_millis(8));
            if expect(self) {
                return;
            }
        }
        panic!("no {what} within 5 s");
    }

    /// Clicks at a logical position and waits for its
    /// `selectionChanged`.
    fn click(&self, position: [f32; 2]) -> JsonValue {
        let mut down = PointerInput::new(PointerPhase::Down, position);
        down.button = Some(PointerButton::Left);
        down.buttons.insert(PointerButton::Left);
        let mut up = PointerInput::new(PointerPhase::Up, position);
        up.button = Some(PointerButton::Left);
        self.until(
            &[
                SceneUpdate::Input(RenderInput::Pointer(down)),
                SceneUpdate::Input(RenderInput::Pointer(up)),
            ],
            |rig| rig.selection().is_some(),
            &format!("{EVENT_SELECTION_CHANGED} for a click at {position:?}"),
        );
        self.selection().unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

#[test]
fn clicking_the_cube_selects_it_through_the_id_pass() {
    let rig = Rig::spawn();
    let ids = rig.click([160.0, 120.0]);
    assert_eq!(
        ids,
        JsonValue::from(vec![CUBE]),
        "the viewport centre is the cube"
    );
}

#[test]
fn clicking_empty_space_clears_the_selection() {
    let rig = Rig::spawn();
    let ids = rig.click([4.0, 4.0]);
    assert_eq!(
        ids,
        JsonValue::from(Vec::<String>::new()),
        "the corner is background"
    );
}

#[test]
fn middle_drag_pans_the_camera() {
    let rig = Rig::spawn();
    let mut down = PointerInput::new(PointerPhase::Down, [160.0, 120.0]);
    down.button = Some(PointerButton::Middle);
    down.buttons.insert(PointerButton::Middle);
    let mut drag = PointerInput::new(PointerPhase::Move, [200.0, 120.0]);
    drag.delta = [40.0, 0.0];
    drag.buttons.insert(PointerButton::Middle);
    rig.until(
        &[
            SceneUpdate::Input(RenderInput::Pointer(down)),
            SceneUpdate::Input(RenderInput::Pointer(drag)),
        ],
        |rig| rig.camera().is_some(),
        &format!("{EVENT_CAMERA_CHANGE} for a middle drag"),
    );
    let target = rig.camera().unwrap()[FIELD_TARGET].clone();
    assert_ne!(
        target,
        json!([0.0, 0.25, 0.0]),
        "a middle drag must move the camera target off its default"
    );
}
