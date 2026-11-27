use std::sync::{Arc, Mutex};

use super::*;
use crate::{FrameOutlet, FrameSink, RenderEvent};

#[test]
fn frame_kinds_combine_and_answer_membership() {
    let kinds = FrameKinds::IOSURFACE.union(FrameKinds::READBACK);
    assert!(kinds.contains(FrameKinds::IOSURFACE));
    assert!(kinds.contains(FrameKinds::READBACK));
    assert!(!kinds.contains(FrameKinds::SHARED_TEXTURE));
    assert!(!kinds.is_empty());
    assert!(FrameKinds::empty().is_empty());
}

#[test]
fn the_preferred_kind_is_zero_copy_when_one_is_offered() {
    assert_eq!(
        FrameKinds::IOSURFACE
            .union(FrameKinds::READBACK)
            .preferred(),
        PresentMode::IoSurface
    );
    assert_eq!(
        FrameKinds::SHARED_TEXTURE
            .union(FrameKinds::READBACK)
            .preferred(),
        PresentMode::SharedTexture
    );
    assert_eq!(
        FrameKinds::DMA_BUF.union(FrameKinds::READBACK).preferred(),
        PresentMode::DmaBuf
    );
    assert_eq!(FrameKinds::READBACK.preferred(), PresentMode::Readback);
}

#[test]
fn capabilities_always_include_the_cpu_readback_fallback() {
    let capabilities = SourceCapabilities::new(
        FrameKinds::SHARED_TEXTURE,
        PresentMode::SharedTexture,
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
    );
    assert!(capabilities.kinds.contains(FrameKinds::READBACK));
    let portable = SourceCapabilities::default();
    assert_eq!(portable.kinds, FrameKinds::READBACK);
    assert_eq!(portable.preferred, PresentMode::Readback);
    assert_eq!(portable.format, FrameFormat::Rgba8);
    assert_eq!(portable.color_space, ColorSpace::Srgb);
}

/// A driven `Runtime` double that records what the adapter forwards.
#[derive(Clone, Default)]
struct RecordingRuntime {
    state: Arc<Mutex<Recorded>>,
}

#[derive(Clone)]
struct RecordingHandle {
    state: Arc<Mutex<Recorded>>,
}

#[derive(Default)]
struct Recorded {
    spawned: usize,
    ticks: Vec<(f64, f64)>,
    updates: Vec<String>,
    visible: Vec<bool>,
    continuous: Vec<bool>,
    rates: Vec<Option<u32>>,
    scales: Vec<f32>,
    sizes: Vec<PhysicalSize>,
    shutdown: bool,
    listeners: Vec<u64>,
    removed_listeners: Vec<u64>,
}

impl Recorded {
    fn lock(state: &Arc<Mutex<Recorded>>) -> std::sync::MutexGuard<'_, Recorded> {
        state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Runtime for RecordingRuntime {
    type Scene = ();
    type Handle = RecordingHandle;

    fn spawn(&self, _scene: (), _outlet: FrameOutlet, _events: EventSink) -> RecordingHandle {
        Recorded::lock(&self.state).spawned += 1;
        RecordingHandle {
            state: self.state.clone(),
        }
    }

    fn id(&self) -> u64 {
        42
    }

    fn tick(&self, now: f64, interval: f64) {
        Recorded::lock(&self.state).ticks.push((now, interval));
    }

    fn update_capacity(&self) -> usize {
        17
    }

    fn max_frame_rate(&self) -> Option<u32> {
        Some(30)
    }

    fn add_frame_rate_listener(&self, _listener: Arc<dyn Fn() + Send + Sync>) -> u64 {
        let mut state = Recorded::lock(&self.state);
        let id = state.listeners.len() as u64 + 1;
        state.listeners.push(id);
        id
    }

    fn remove_frame_rate_listener(&self, id: u64) {
        Recorded::lock(&self.state).removed_listeners.push(id);
    }

    fn force_device_lost(&self) -> bool {
        true
    }

    #[cfg(target_os = "windows")]
    fn pin_adapter(&self, luid: AdapterLuid) -> AdapterLuid {
        luid
    }
}

impl ViewHandle for RecordingHandle {
    fn update(&self, update: RenderUpdate) {
        let name = match update {
            RenderUpdate::Prop { name, .. } | RenderUpdate::Command { name, .. } => {
                name.to_string()
            }
            RenderUpdate::AnimatedNumber { name, .. }
            | RenderUpdate::AnimatedColor { name, .. } => name.to_string(),
            _ => "other".to_owned(),
        };
        Recorded::lock(&self.state).updates.push(name);
    }

    fn set_visible(&self, visible: bool) {
        Recorded::lock(&self.state).visible.push(visible);
    }

    fn set_continuous(&self, continuous: bool) {
        Recorded::lock(&self.state).continuous.push(continuous);
    }

    fn set_frame_rate(&self, rate: Option<u32>) {
        Recorded::lock(&self.state).rates.push(rate);
    }

    fn set_scale_factor(&self, scale: f32) {
        Recorded::lock(&self.state).scales.push(scale);
    }

    fn resize(&self, size: PhysicalSize) {
        Recorded::lock(&self.state).sizes.push(size);
    }

    fn shutdown(&self) {
        Recorded::lock(&self.state).shutdown = true;
    }
}

fn test_binding() -> ViewBinding {
    let sink: FrameSink = Arc::new(|_| {});
    ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_: RenderEvent| {}),
        size: PhysicalSize::new(640, 480),
        scale: 2.0,
    }
}

fn driven_source() -> RuntimeSource<RecordingRuntime, fn() -> ()> {
    let capabilities = SourceCapabilities::new(
        FrameKinds::IOSURFACE,
        PresentMode::IoSurface,
        FrameFormat::Bgra8,
        ColorSpace::Srgb,
    );
    RuntimeSource::new(RecordingRuntime::default(), capabilities, || ())
}

#[test]
fn a_runtime_source_is_a_driven_source_with_the_backends_capabilities() {
    let source = driven_source();
    assert_eq!(source.clock(), FrameClock::Driven);
    let capabilities = source.capabilities();
    assert!(capabilities.kinds.contains(FrameKinds::IOSURFACE));
    assert!(capabilities.kinds.contains(FrameKinds::READBACK));
    assert_eq!(capabilities.preferred, PresentMode::IoSurface);
    assert_eq!(capabilities.format, FrameFormat::Bgra8);
}

#[test]
fn attach_spawns_the_view_and_applies_the_binding() {
    let source = driven_source();
    let state = source.runtime().state.clone();
    let attached = source.attach(test_binding());
    {
        let state = Recorded::lock(&state);
        assert_eq!(state.spawned, 1);
        // The binding's initial size and scale land on the fresh handle.
        assert_eq!(state.sizes, [PhysicalSize::new(640, 480)]);
        assert_eq!(state.scales, [2.0]);
    }
    // The view's control channel forwards to the handle.
    attached.view.set_visible(false);
    attached.view.set_continuous(true);
    attached.view.set_frame_rate(Some(60));
    attached.view.resize(PhysicalSize::new(800, 600));
    attached.view.set_scale_factor(1.0);
    // The update channel is the scene layer's.
    let updates = attached.updates.expect("a scene-driven source has one");
    updates(RenderUpdate::Prop {
        name: "shading".into(),
        value: None,
    });
    attached.view.shutdown();
    let state = Recorded::lock(&state);
    assert_eq!(state.visible, [false]);
    assert_eq!(state.continuous, [true]);
    assert_eq!(state.rates, [Some(60)]);
    assert_eq!(state.sizes.len(), 2);
    assert_eq!(state.sizes[1], PhysicalSize::new(800, 600));
    assert_eq!(state.scales, [2.0, 1.0]);
    assert_eq!(state.updates, ["shading"]);
    assert!(state.shutdown);
}

#[test]
fn the_clock_caps_and_diagnostics_delegate_to_the_runtime() {
    let source = driven_source();
    assert_eq!(source.id(), 42);
    source.tick(1.5, 1.0 / 60.0);
    assert_eq!(source.max_frame_rate(), Some(30));
    let listener = source.add_frame_rate_listener(Arc::new(|| {}));
    source.remove_frame_rate_listener(listener);
    assert_eq!(source.update_capacity(), 17);
    assert!(source.force_device_lost());
    let state = Recorded::lock(&source.runtime().state);
    assert_eq!(state.ticks, [(1.5, 1.0 / 60.0)]);
    assert_eq!(state.listeners, [1]);
    assert_eq!(state.removed_listeners, [1]);
}

/// A bare pushing source needs none of the scene layer: the defaults
/// answer the host's domain queries.
#[test]
fn a_bare_source_gets_the_contracts_defaults() {
    struct Bare;
    impl FrameSource for Bare {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities::default()
        }
        fn clock(&self) -> FrameClock {
            FrameClock::Pushing
        }
        fn id(&self) -> u64 {
            7
        }
        fn attach(&self, _view: ViewBinding) -> AttachedView {
            unreachable!("the test never attaches")
        }
    }
    let source = Bare;
    // A pushing source is never ticked, and the defaults are inert.
    source.tick(0.0, 0.0);
    assert_eq!(source.max_frame_rate(), None);
    assert_eq!(source.add_frame_rate_listener(Arc::new(|| {})), 0);
    source.remove_frame_rate_listener(0);
    assert_eq!(source.update_capacity(), DEFAULT_UPDATE_CAPACITY);
    assert!(!source.force_device_lost());
}
