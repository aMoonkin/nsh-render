use std::sync::{Arc, Mutex};

use nsh_render_core::{
    ColorSpace, EventSink, FrameFormat, FrameKinds, FrameOutlet, FrameSink, PresentMode,
    RenderEvent,
};

use super::*;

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
    resets: usize,
    recovers: usize,
    shutdown: bool,
    listeners: Vec<u64>,
    removed_listeners: Vec<u64>,
    preferred_format: Option<FrameFormat>,
    #[cfg(target_os = "linux")]
    preferred_modifiers: Option<(FrameFormat, Vec<u64>)>,
    fallback_format: Option<FrameFormat>,
}

impl Recorded {
    fn lock(state: &Arc<Mutex<Recorded>>) -> std::sync::MutexGuard<'_, Recorded> {
        state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Runtime for RecordingRuntime {
    type Content = ();
    type Handle = RecordingHandle;

    fn spawn(&self, _content: (), _outlet: FrameOutlet, _events: EventSink) -> RecordingHandle {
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

    fn prefer_target_format(&self, format: FrameFormat) {
        Recorded::lock(&self.state).preferred_format = Some(format);
    }

    #[cfg(target_os = "linux")]
    fn prefer_dmabuf_modifiers(&self, format: FrameFormat, modifiers: &[u64]) {
        Recorded::lock(&self.state).preferred_modifiers = Some((format, modifiers.to_vec()));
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

    fn reset(&self) {
        Recorded::lock(&self.state).resets += 1;
    }

    fn recover(&self) {
        Recorded::lock(&self.state).recovers += 1;
    }

    fn shutdown(&self) {
        Recorded::lock(&self.state).shutdown = true;
    }

    fn fallback_dmabuf_format(&self, alternate: FrameFormat) -> bool {
        Recorded::lock(&self.state).fallback_format = Some(alternate);
        true
    }
}

fn test_binding() -> ViewBinding {
    let sink: FrameSink = Arc::new(|_| {});
    ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_: RenderEvent| {}),
        size: PhysicalSize::new(640, 480),
        scale: 2.0,
        targets: None,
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
    assert!(
        !capabilities.kinds.contains(FrameKinds::READBACK),
        "a GPU source declares only what it can deliver"
    );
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
    attached.view.reset();
    attached.view.recover();
    // The view's ordered updates reach the worker's update queue.
    let updates = attached.updates.expect("a runtime source has one");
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
    assert_eq!(state.resets, 1);
    assert_eq!(state.recovers, 1);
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
    // A runtime without demand tracking keeps ticking, its wake hooks are
    // inert, and the platform presenter reports its statistics.
    assert!(source.needs_tick());
    assert_eq!(source.add_wake_listener(Arc::new(|| {})), 0);
    source.remove_wake_listener(0);
    assert!(!source.reports_frame_stats());
    assert_eq!(source.update_capacity(), 17);
    assert!(source.force_device_lost());
    let state = Recorded::lock(&source.runtime().state);
    assert_eq!(state.ticks, [(1.5, 1.0 / 60.0)]);
    assert_eq!(state.listeners, [1]);
    assert_eq!(state.removed_listeners, [1]);
}

#[test]
fn format_hints_and_dmabuf_fallbacks_forward_to_the_runtime_and_handle() {
    let source = driven_source();
    source.prefer_target_format(FrameFormat::Bgra8);
    #[cfg(target_os = "linux")]
    source.prefer_dmabuf_modifiers(FrameFormat::Bgra8, &[0, 0x1000]);
    let attached = source.attach(test_binding());
    assert!(attached.view.fallback_dmabuf_format(FrameFormat::Rgba8));
    let state = Recorded::lock(&source.runtime().state);
    assert_eq!(state.preferred_format, Some(FrameFormat::Bgra8));
    #[cfg(target_os = "linux")]
    assert_eq!(
        state.preferred_modifiers,
        Some((FrameFormat::Bgra8, vec![0, 0x1000]))
    );
    assert_eq!(state.fallback_format, Some(FrameFormat::Rgba8));
}
