//! The frame-source interface, proven without a GPU backend: a driven and a
//! pushing test source, both producing CPU readback frames, are accepted
//! by the presenter path the platform hosts build ([`gated_frame_sink`]).
//! A third double writes only the six required methods — the shrunken
//! seam — and still presents.
//!
//! The doubles stand in for a bring-your-own-renderer integration: they
//! implement [`FrameSource`] directly, never name the scene vocabulary,
//! and the tests exercise capabilities, both clock modes, backpressure,
//! release, hidden views and resize through the public contract alone.

#![cfg(not(target_arch = "wasm32"))]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use nsh_render_component::gated_frame_sink;
use nsh_render_core::{
    AttachedView, ColorSpace, EventSink, Frame, FrameClock, FrameDelivery, FrameFormat, FrameKinds,
    FrameOutlet, FrameSink, FrameSource, PhysicalSize, PresentMode, RenderFrame,
    SourceCapabilities, SourceView, TARGET_SLOTS, ViewBinding,
};

/// A solid-color CPU frame of `size`.
fn frame(size: PhysicalSize, serial: u64) -> Frame {
    let texels = size.width as usize * size.height as usize;
    Frame::Readback(RenderFrame {
        pixels: vec![0xAB; texels * 4],
        size,
        serial,
        generation: 1,
    })
}

/// The host side both platform hosts build: the liveness gate in front of
/// a presenter. This double records what it accepted and holds the
/// deliveries until the test releases them, so the release ledger is
/// observable.
#[derive(Default)]
struct Recording {
    accepted: Mutex<Vec<(u64, PhysicalSize)>>,
    held: Mutex<Vec<FrameDelivery>>,
}

impl Recording {
    fn sink(self: &Arc<Self>) -> FrameSink {
        gated_frame_sink(Arc::new(AtomicBool::new(true)), {
            let recording = self.clone();
            move |delivery| {
                let mut accepted = recording.accepted.lock().unwrap_or_else(|e| e.into_inner());
                accepted.push((delivery.serial(), delivery.size()));
                drop(accepted);
                recording
                    .held
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(delivery);
            }
        })
    }

    /// The `(serial, size)` facts the presenter accepted.
    fn accepted(&self) -> Vec<(u64, PhysicalSize)> {
        self.accepted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Drops every held delivery: the presenter's release.
    fn release_all(&self) {
        self.held.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Drops the oldest held delivery.
    fn release_one(&self) {
        self.held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(0);
    }
}

/// One test rig: the recording presenter, the outlet handed to the source
/// and the view the source attached.
struct Rig<S: FrameSource> {
    source: S,
    recording: Arc<Recording>,
    attached: AttachedView,
}

fn attach<S: FrameSource>(source: S, size: PhysicalSize) -> Rig<S> {
    let recording = Arc::new(Recording::default());
    let events: EventSink = Arc::new(|_| {});
    let attached = source.attach(ViewBinding {
        outlet: FrameOutlet::new(recording.sink()),
        events,
        size,
        scale: 1.0,
    });
    Rig {
        source,
        recording,
        attached,
    }
}

/// A driven test double: the platform ticks it, and it presents through
/// the outlet's `present`, as a backend with its own target pool would.
struct DrivenSource {
    views: Mutex<Vec<Arc<DrivenView>>>,
}

struct DrivenView {
    outlet: FrameOutlet,
    visible: AtomicBool,
    size: Mutex<PhysicalSize>,
    serial: AtomicU64,
    shutdown: AtomicBool,
}

impl DrivenSource {
    fn new() -> Self {
        Self {
            views: Mutex::new(Vec::new()),
        }
    }
}

impl DrivenView {
    /// One worker turn of a tick: the same rule the contract names — a
    /// hidden or zero-sized view receives no work.
    fn tick(&self) {
        if !self.visible.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let size = *self.size.lock().unwrap_or_else(|e| e.into_inner());
        if size.width == 0 || size.height == 0 {
            return;
        }
        let serial = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        self.outlet.present(frame(size, serial));
    }
}

impl FrameSource for DrivenSource {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Driven
    }

    fn attach(&self, view: ViewBinding) -> AttachedView {
        let view = Arc::new(DrivenView {
            outlet: view.outlet,
            visible: AtomicBool::new(true),
            size: Mutex::new(view.size),
            serial: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        });
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(view.clone());
        AttachedView {
            view,
            updates: None,
        }
    }

    fn id(&self) -> u64 {
        1
    }

    fn tick(&self, _now: f64, _interval: f64) {
        for view in self.views.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            view.tick();
        }
    }
}

impl SourceView for DrivenView {
    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    fn set_continuous(&self, _continuous: bool) {}

    fn set_frame_rate(&self, _rate: Option<u32>) {}

    fn set_scale_factor(&self, _scale: f32) {}

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

/// A pushing test double: the renderer owns its loop. `pump` is the
/// deterministic stand-in for that loop: it takes a credit before
/// producing and counts the turns it had to skip.
struct PushingSource {
    views: Mutex<Vec<Arc<PushingView>>>,
}

struct PushingView {
    outlet: FrameOutlet,
    visible: AtomicBool,
    size: Mutex<PhysicalSize>,
    serial: AtomicU64,
    /// The pumps that found no credit: backpressure respected.
    starved: AtomicUsize,
    shutdown: AtomicBool,
}

impl PushingSource {
    fn new() -> Self {
        Self {
            views: Mutex::new(Vec::new()),
        }
    }

    /// One turn of the source's own render loop.
    fn pump(&self) {
        for view in self.views.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            view.pump();
        }
    }

    fn starved(&self) -> usize {
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|view| view.starved.load(Ordering::Acquire))
            .sum()
    }
}

impl PushingView {
    fn pump(&self) {
        if !self.visible.load(Ordering::Acquire) || self.shutdown.load(Ordering::Acquire) {
            return;
        }
        let size = *self.size.lock().unwrap_or_else(|e| e.into_inner());
        if size.width == 0 || size.height == 0 {
            return;
        }
        // The credit comes first: a pushing source never produces a frame
        // the presenter has not released.
        let Some(lease) = self.outlet.acquire() else {
            self.starved.fetch_add(1, Ordering::AcqRel);
            return;
        };
        let serial = self.serial.fetch_add(1, Ordering::AcqRel) + 1;
        self.outlet.deliver(lease, frame(size, serial));
    }
}

impl FrameSource for PushingSource {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing
    }

    fn attach(&self, view: ViewBinding) -> AttachedView {
        let view = Arc::new(PushingView {
            outlet: view.outlet,
            visible: AtomicBool::new(true),
            size: Mutex::new(view.size),
            serial: AtomicU64::new(0),
            starved: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
        });
        self.views
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(view.clone());
        AttachedView {
            view,
            updates: None,
        }
    }

    fn id(&self) -> u64 {
        2
    }

    fn tick(&self, _now: f64, _interval: f64) {
        panic!("a pushing source is never ticked");
    }
}

impl SourceView for PushingView {
    fn set_visible(&self, visible: bool) {
        self.visible.store(visible, Ordering::Release);
    }

    fn set_continuous(&self, _continuous: bool) {}

    fn set_frame_rate(&self, _rate: Option<u32>) {}

    fn set_scale_factor(&self, _scale: f32) {}

    fn resize(&self, size: PhysicalSize) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner()) = size;
    }

    fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

const SIZE: PhysicalSize = PhysicalSize {
    width: 4,
    height: 2,
};

/// The shrunken seam: a source that writes only the six required methods —
/// `capabilities`, `clock` and `attach` on `FrameSource`, and `set_visible`,
/// `resize` and `shutdown` on `SourceView`. The diagnostics label (`id`)
/// and the loop refinements (`set_continuous`, `set_frame_rate`,
/// `set_scale_factor`) stay at the traits' defaults.
struct SixMethodSource;

struct SixMethodView;

impl FrameSource for SixMethodSource {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::default()
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing
    }

    fn attach(&self, binding: ViewBinding) -> AttachedView {
        // The first frame goes out on attach: the pushing rule — credit
        // first, then deliver — is the only bookkeeping the source owns.
        if let Some(lease) = binding.outlet.acquire() {
            binding.outlet.deliver(lease, frame(binding.size, 1));
        }
        AttachedView::new(Arc::new(SixMethodView))
    }
}

impl SourceView for SixMethodView {
    fn set_visible(&self, _visible: bool) {}

    fn resize(&self, _size: PhysicalSize) {}

    fn shutdown(&self) {}
}

#[test]
fn a_bare_source_declares_the_portable_capabilities() {
    let capabilities = DrivenSource::new().capabilities();
    assert!(capabilities.kinds.contains(FrameKinds::READBACK));
    assert_eq!(capabilities.preferred, PresentMode::Readback);
    assert_eq!(capabilities.format, FrameFormat::Rgba8);
    assert_eq!(capabilities.color_space, ColorSpace::Srgb);
}

#[test]
fn the_clock_mode_is_part_of_the_declaration() {
    assert_eq!(DrivenSource::new().clock(), FrameClock::Driven);
    assert_eq!(PushingSource::new().clock(), FrameClock::Pushing);
}

#[test]
fn a_driven_source_renders_when_the_host_ticks_it() {
    let rig = attach(DrivenSource::new(), SIZE);
    assert!(rig.attached.updates.is_none(), "a bare source has no scene");
    rig.source.tick(0.0, 1.0 / 60.0);
    rig.source.tick(1.0 / 60.0, 1.0 / 60.0);
    assert_eq!(
        rig.recording.accepted(),
        [(1, SIZE), (2, SIZE)],
        "each tick presents one CPU frame",
    );
}

#[test]
fn a_driven_source_gives_a_resized_view_the_new_extent() {
    let rig = attach(DrivenSource::new(), SIZE);
    rig.source.tick(0.0, 1.0 / 60.0);
    let bigger = PhysicalSize::new(8, 6);
    rig.attached.view.resize(bigger);
    rig.source.tick(1.0 / 60.0, 1.0 / 60.0);
    assert_eq!(rig.recording.accepted(), [(1, SIZE), (2, bigger)]);
}

#[test]
fn a_hidden_or_empty_view_receives_no_work_from_a_driven_source() {
    let rig = attach(DrivenSource::new(), SIZE);
    rig.attached.view.set_visible(false);
    rig.source.tick(0.0, 1.0 / 60.0);
    rig.attached.view.set_visible(true);
    rig.attached.view.resize(PhysicalSize::new(0, 0));
    rig.source.tick(1.0 / 60.0, 1.0 / 60.0);
    assert!(rig.recording.accepted().is_empty());
}

#[test]
fn a_pushing_source_presents_when_it_has_a_frame() {
    let rig = attach(PushingSource::new(), SIZE);
    rig.source.pump();
    rig.source.pump();
    assert_eq!(rig.recording.accepted(), [(1, SIZE), (2, SIZE)]);
}

#[test]
fn a_pushing_source_gives_a_resized_view_the_new_extent() {
    let rig = attach(PushingSource::new(), SIZE);
    rig.source.pump();
    let bigger = PhysicalSize::new(8, 6);
    rig.attached.view.resize(bigger);
    rig.source.pump();
    assert_eq!(rig.recording.accepted(), [(1, SIZE), (2, bigger)]);
}

#[test]
fn a_hidden_or_empty_view_receives_no_work_from_a_pushing_source() {
    let rig = attach(PushingSource::new(), SIZE);
    rig.attached.view.set_visible(false);
    rig.source.pump();
    rig.attached.view.set_visible(true);
    rig.attached.view.resize(PhysicalSize::new(0, 0));
    rig.source.pump();
    assert!(rig.recording.accepted().is_empty());
    assert_eq!(rig.source.starved(), 0, "no credit was ever taken");
}

#[test]
fn a_pushing_source_never_outruns_the_presenter() {
    let rig = attach(PushingSource::new(), SIZE);
    // The presenter holds every delivery: after TARGET_SLOTS the source
    // finds no credit and must skip, not produce anyway.
    for _ in 0..TARGET_SLOTS {
        rig.source.pump();
    }
    assert_eq!(rig.recording.accepted().len(), TARGET_SLOTS);
    rig.source.pump();
    rig.source.pump();
    assert_eq!(rig.recording.accepted().len(), TARGET_SLOTS);
    assert_eq!(rig.source.starved(), 2);

    // A release opens exactly one credit.
    rig.recording.release_one();
    rig.source.pump();
    assert_eq!(rig.recording.accepted().len(), TARGET_SLOTS + 1);
    rig.source.pump();
    assert_eq!(rig.recording.accepted().len(), TARGET_SLOTS + 1);
    assert_eq!(rig.source.starved(), 3);

    // Releasing the rest lets the loop run again.
    rig.recording.release_all();
    for _ in 0..TARGET_SLOTS {
        rig.source.pump();
    }
    assert_eq!(rig.recording.accepted().len(), 2 * TARGET_SLOTS + 1);
}

#[test]
fn a_shut_down_view_produces_no_more_frames() {
    let rig = attach(PushingSource::new(), SIZE);
    rig.source.pump();
    rig.attached.view.shutdown();
    rig.source.pump();
    assert_eq!(rig.recording.accepted(), [(1, SIZE)]);
}

#[test]
fn a_source_with_only_the_six_required_methods_presents() {
    let rig = attach(SixMethodSource, SIZE);
    assert_eq!(
        rig.recording.accepted(),
        [(1, SIZE)],
        "the frame passed the gate to the presenter"
    );
}
