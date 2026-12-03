//! The update channel at the renderer interface, proven without a scene: a
//! bare source attaches with `updates: Some`, and the host rules both
//! platform hosts share — prop interpretation, the forwarding rule and the
//! JS `pointer` command — deliver a prop, a command and pointer input to
//! the sink the attach returned, in order.
//!
//! The doubles stand in for a bring-your-own-renderer integration: the
//! source implements [`Renderer`] directly and never names the scene
//! vocabulary, and the host double is built from the same component rules
//! the macOS and Windows hosts call.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::{Arc, Mutex};

use nsh_render_component::{HostProp, PointerAdapter};
use nsh_render_core::{
    AttachedView, EventSink, FrameClock, FrameOutlet, FrameSink, PhysicalSize, PointerPhase,
    RenderInput, RenderUpdate, Renderer, SourceCapabilities, SourceView, ViewBinding,
};
use serde_json::{Value as JsonValue, json};

/// What the bare source received through its update channel.
#[derive(Debug, PartialEq)]
enum Received {
    Prop(String, Option<JsonValue>),
    Command(String, JsonValue),
    Pointer(PointerPhase, [f32; 2]),
}

/// A bare pushing source: no scene, no runtime — but it asks for the view's
/// update channel and records what arrives.
#[derive(Clone, Default)]
struct ListeningSource {
    received: Arc<Mutex<Vec<Received>>>,
    rates: Arc<Mutex<Vec<Option<u32>>>>,
    continuous: Arc<Mutex<Vec<bool>>>,
}

#[derive(Default)]
struct ListeningView {
    rates: Arc<Mutex<Vec<Option<u32>>>>,
    continuous: Arc<Mutex<Vec<bool>>>,
}

impl Renderer for ListeningSource {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing
    }

    fn attach(&self, view: ViewBinding) -> AttachedView {
        let _ = view;
        let updates = {
            let received = self.received.clone();
            Arc::new(move |update: RenderUpdate| {
                let received = &mut *received.lock().unwrap_or_else(|e| e.into_inner());
                match update {
                    RenderUpdate::Prop { name, value } => {
                        received.push(Received::Prop(name.to_string(), value));
                    }
                    RenderUpdate::Command { name, args } => {
                        received.push(Received::Command(name.to_string(), args));
                    }
                    RenderUpdate::Input(RenderInput::Pointer(pointer)) => {
                        received.push(Received::Pointer(pointer.phase, pointer.position));
                    }
                    _ => {}
                }
            })
        };
        AttachedView {
            view: Arc::new(ListeningView {
                rates: self.rates.clone(),
                continuous: self.continuous.clone(),
            }),
            updates: Some(updates),
        }
    }

    fn id(&self) -> u64 {
        1
    }
}

impl SourceView for ListeningView {
    fn set_visible(&self, _visible: bool) {}

    fn set_continuous(&self, continuous: bool) {
        self.continuous
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(continuous);
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        self.rates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(rate);
    }

    fn set_scale_factor(&self, _scale: f32) {}

    fn resize(&self, _size: PhysicalSize) {}

    fn shutdown(&self) {}
}

/// The host double: the rules the macOS host applies in `set_prop` and
/// `command`, and the Windows host applies to the JS `pointer` command,
/// over one attached view. Every prop and command reaches the update
/// channel; the host-interpreted props also steer the control channel.
struct Host {
    attached: AttachedView,
    pointer: PointerAdapter,
}

impl Host {
    fn attach<S: Renderer>(source: &S) -> Self {
        let events: EventSink = Arc::new(|_| {});
        let frames: FrameSink = Arc::new(|_| {});
        let attached = source.attach(ViewBinding {
            outlet: FrameOutlet::new(frames),
            events,
            size: PhysicalSize::new(640, 480),
            scale: 2.0,
            targets: None,
        });
        Self {
            attached,
            pointer: PointerAdapter::new(),
        }
    }

    fn set_prop(&mut self, name: &str, value: Option<&JsonValue>) {
        match HostProp::parse(name, value) {
            HostProp::Paused(paused) => self.attached.view.set_continuous(!paused),
            HostProp::FrameRate(rate) => self.attached.view.set_frame_rate(rate),
            HostProp::RenderScale(scale) => self
                .attached
                .view
                .set_render_scale(nsh_render_component::control::render_scale(scale)),
            HostProp::Unknown => {}
        }
        self.forward(RenderUpdate::Prop {
            name: name.into(),
            value: value.cloned(),
        });
    }

    fn command(&mut self, name: &str, args: &JsonValue) {
        self.forward(RenderUpdate::Command {
            name: name.into(),
            args: args.clone(),
        });
    }

    fn pointer(&mut self, args: &JsonValue) {
        for input in self.pointer.updates(args) {
            self.forward(RenderUpdate::Input(input));
        }
    }

    /// The forwarding rule both platform hosts apply: the update channel
    /// receives what the view is sent, and a `None` attachment drops it.
    fn forward(&self, update: RenderUpdate) {
        if let Some(updates) = &self.attached.updates {
            updates(update);
        }
    }
}

#[test]
fn a_bare_source_that_takes_the_channel_receives_props_a_command_and_input() {
    let source = ListeningSource::default();
    let received = source.received.clone();
    let rates = source.rates.clone();
    let continuous = source.continuous.clone();
    let mut host = Host::attach(&source);
    assert!(
        host.attached.updates.is_some(),
        "the source took the update channel"
    );

    // A host-interpreted prop: the control channel moves, and the prop is
    // forwarded like any other.
    host.set_prop("frameRate", Some(&json!(30)));
    host.set_prop("paused", Some(&json!(true)));
    // An application prop the host does not interpret: forwarded untouched.
    host.set_prop("shading", Some(&json!("normals")));
    // A command.
    host.command("resetCamera", &json!({ "instant": true }));
    // One pointer drag: down, move, up.
    host.pointer(&json!({ "phase": "down", "x": 10, "y": 20, "button": "left" }));
    host.pointer(&json!({ "phase": "move", "x": 14, "y": 26, "pressed": "left" }));
    host.pointer(&json!({ "phase": "up", "x": 14, "y": 26, "button": "left" }));

    assert_eq!(
        *rates.lock().unwrap_or_else(|e| e.into_inner()),
        [Some(30)],
        "the host-interpreted prop reached the control channel"
    );
    assert_eq!(
        *continuous.lock().unwrap_or_else(|e| e.into_inner()),
        [false],
        "paused maps to the control channel's continuous flag"
    );
    assert_eq!(
        *received.lock().unwrap_or_else(|e| e.into_inner()),
        [
            Received::Prop("frameRate".to_owned(), Some(json!(30))),
            Received::Prop("paused".to_owned(), Some(json!(true))),
            Received::Prop("shading".to_owned(), Some(json!("normals"))),
            Received::Command("resetCamera".to_owned(), json!({ "instant": true })),
            Received::Pointer(PointerPhase::Down, [10.0, 20.0]),
            Received::Pointer(PointerPhase::Move, [14.0, 26.0]),
            Received::Pointer(PointerPhase::Up, [14.0, 26.0]),
        ],
        "the channel carries props, the command and the input, in order"
    );
}

/// A `None` attachment is not an error: the host drops what it cannot
/// deliver, as it always has.
#[test]
fn a_source_without_the_channel_has_the_updates_dropped() {
    struct Silent;
    impl Renderer for Silent {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::default()
        }
        fn clock(&self) -> FrameClock {
            FrameClock::Pushing
        }
        fn attach(&self, view: ViewBinding) -> AttachedView {
            let _ = view;
            AttachedView {
                view: Arc::new(ListeningView::default()),
                updates: None,
            }
        }
        fn id(&self) -> u64 {
            2
        }
    }

    let mut host = Host::attach(&Silent);
    assert!(host.attached.updates.is_none());
    host.set_prop("shading", Some(&json!("flat")));
    host.command("resetCamera", &json!({}));
    host.pointer(&json!({ "phase": "down", "x": 1, "y": 1, "button": "left" }));
}
