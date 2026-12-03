//! The stage 2 host-owned target worker tests.
//!
//! Every test renders through a real IOSurface-backed [`Targets`] mock, so
//! the import cache, the MSAA resolve and device recovery run against the
//! same Metal path the host drives in production.

use std::{
    ffi::c_void,
    ptr::NonNull,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, EventSink, FrameFormat, FrameOutlet, FrameSink,
    PhysicalSize, PresentMode, RenderError, RenderEvent, RenderStats, TargetCompletion,
    TargetDescription, TargetHandle, TargetLease, Targets,
};
use objc2_core_foundation::CFRetained;
use objc2_io_surface::IOSurfaceRef;

use super::support::{wait_for, wait_for_at_most};
use crate::present::iosurface::test_surface;
use crate::*;

/// Locks a mutex, recovering a poisoned lock: a test assertion that
/// panicked while holding it must not cascade into a second panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// A retained IOSurface the mock pool hands out.
struct Surface(CFRetained<IOSurfaceRef>);

// SAFETY: an IOSurface is reference counted and CFRetain/CFRelease are
// thread-safe; the mock only reads the retained pointer.
unsafe impl Send for Surface {}
// SAFETY: shared access only reads the retained pointer.
unsafe impl Sync for Surface {}

impl Clone for Surface {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Surface {
    /// The raw pointer a source imports.
    fn ptr(&self) -> NonNull<c_void> {
        NonNull::new(self.0.as_ref() as *const IOSurfaceRef as *mut c_void)
            .expect("a retained IOSurface is never null")
    }
}

/// One slot of the mock's current generation.
struct MockSlot {
    surface: Surface,
    generation: u64,
    borrowed: bool,
}

/// The mock's mutable state: the granted description and its slots.
struct MockState {
    description: TargetDescription,
    slots: Vec<MockSlot>,
}

/// One frame submitted back to the mock.
#[derive(Clone, Copy, Debug)]
struct Submission {
    generation: u64,
    size: PhysicalSize,
    completion: TargetCompletion,
}

/// The state shared by the mock pool and every lease it hands out.
struct MockInner {
    state: Mutex<MockState>,
    /// When set, every acquire reports an exhausted pool.
    blocked: AtomicBool,
    /// How often a slot's handle was imported (one per cache miss).
    handle_calls: AtomicUsize,
    /// The `(generation, slot)` pairs whose handle was imported.
    imports: Mutex<Vec<(u64, usize)>>,
    /// How often the worker asked for a slot.
    acquire_calls: AtomicUsize,
    /// How often an unsubmitted lease was released unused.
    released: AtomicUsize,
    /// Outstanding leases per host pool generation.
    leased: Mutex<std::collections::HashMap<u64, usize>>,
    /// Frames submitted back, in order.
    submissions: Mutex<Vec<Submission>>,
}

/// A host-owned IOSurface pool, as a presenter exposes it through
/// [`Targets`].
struct MockTargets {
    inner: Arc<MockInner>,
}

impl MockTargets {
    /// A two-generation pool at `size` granting `slot_count` slots.
    ///
    /// Like [`MacTargetPool`], the grant is always single-sampled: an
    /// IOSurface has no multisampled storage, so the worker's negotiated
    /// sample count is what decides the render pass, not this description.
    fn new(size: PhysicalSize, slot_count: usize) -> Self {
        let description = TargetDescription::new(
            1,
            size,
            FrameFormat::Bgra8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            1,
            slot_count,
        );
        let slots = Self::build_slots(size, 1, slot_count);
        Self {
            inner: Arc::new(MockInner {
                state: Mutex::new(MockState { description, slots }),
                blocked: AtomicBool::new(false),
                handle_calls: AtomicUsize::new(0),
                imports: Mutex::new(Vec::new()),
                acquire_calls: AtomicUsize::new(0),
                released: AtomicUsize::new(0),
                leased: Mutex::new(std::collections::HashMap::new()),
                submissions: Mutex::new(Vec::new()),
            }),
        }
    }

    /// Builds `count` fresh slots at `size` in `generation`.
    fn build_slots(size: PhysicalSize, generation: u64, count: usize) -> Vec<MockSlot> {
        (0..count)
            .map(|_| MockSlot {
                surface: Surface(
                    test_surface(size, wgpu::TextureFormat::Bgra8Unorm)
                        .expect("an IOSurface for the mock pool"),
                ),
                generation,
                borrowed: false,
            })
            .collect()
    }

    /// Rebuilds the pool at `size`, bumping its generation.
    fn resize(&self, size: PhysicalSize) {
        let mut state = lock(&self.inner.state);
        let generation = state.description.pool_generation + 1;
        let description = TargetDescription::new(
            generation,
            size,
            state.description.format,
            state.description.color_space,
            state.description.alpha,
            state.description.sample_count,
            state.description.slot_count,
        );
        state.description = description;
        state.slots = Self::build_slots(size, generation, description.slot_count);
    }

    /// Controls whether the pool reports itself exhausted.
    fn set_blocked(&self, blocked: bool) {
        self.inner.blocked.store(blocked, Ordering::Release);
    }

    /// The frames submitted back, in order.
    fn submissions(&self) -> Vec<Submission> {
        lock(&self.inner.submissions).clone()
    }

    /// How often a slot was imported.
    fn handle_calls(&self) -> usize {
        self.inner.handle_calls.load(Ordering::SeqCst)
    }

    /// The slots whose handle was imported in `generation`.
    fn imported_slots(&self, generation: u64) -> Vec<usize> {
        lock(&self.inner.imports)
            .iter()
            .filter(|(imported, _)| *imported == generation)
            .map(|(_, slot)| *slot)
            .collect()
    }

    /// How often the worker asked for a slot.
    fn acquire_calls(&self) -> usize {
        self.inner.acquire_calls.load(Ordering::SeqCst)
    }

    /// How often an unsubmitted lease was released.
    fn released(&self) -> usize {
        self.inner.released.load(Ordering::SeqCst)
    }

    /// The outstanding leases of `generation`.
    fn outstanding(&self, generation: u64) -> usize {
        lock(&self.inner.leased)
            .get(&generation)
            .copied()
            .unwrap_or(0)
    }

    /// The outstanding leases of every generation.
    fn total_outstanding(&self) -> usize {
        lock(&self.inner.leased).values().copied().sum()
    }
}

impl Targets for MockTargets {
    fn description(&self) -> TargetDescription {
        lock(&self.inner.state).description
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
        self.inner.acquire_calls.fetch_add(1, Ordering::SeqCst);
        if self.inner.blocked.load(Ordering::Acquire) {
            return None;
        }
        let mut state = lock(&self.inner.state);
        let slot = state.slots.iter().position(|slot| !slot.borrowed)?;
        state.slots[slot].borrowed = true;
        let generation = state.description.pool_generation;
        let size = state.description.size;
        let surface = state.slots[slot].surface.clone();
        drop(state);
        *lock(&self.inner.leased).entry(generation).or_insert(0) += 1;
        Some(AcquiredTarget::new(
            generation,
            slot,
            size,
            Box::new(MockLease {
                inner: self.inner.clone(),
                slot,
                generation,
                size,
                surface,
            }),
        ))
    }
}

/// One slot's lease: it returns the slot and records the frame's
/// completion.
struct MockLease {
    inner: Arc<MockInner>,
    slot: usize,
    generation: u64,
    size: PhysicalSize,
    surface: Surface,
}

impl MockLease {
    /// Returns the slot to its own generation, if that slot still exists.
    fn finish(&self) {
        {
            let mut leased = lock(&self.inner.leased);
            if let Some(count) = leased.get_mut(&self.generation) {
                *count = count.saturating_sub(1);
            }
        }
        let mut state = lock(&self.inner.state);
        if let Some(slot) = state.slots.get_mut(self.slot)
            && slot.generation == self.generation
        {
            slot.borrowed = false;
        }
    }
}

impl TargetLease for MockLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        self.inner.handle_calls.fetch_add(1, Ordering::SeqCst);
        lock(&self.inner.imports).push((self.generation, self.slot));
        TargetHandle::IoSurface(self.surface.ptr())
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        lock(&self.inner.submissions).push(Submission {
            generation: self.generation,
            size: self.size,
            completion,
        });
        self.finish();
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.inner.released.fetch_add(1, Ordering::SeqCst);
        self.finish();
    }
}

/// One frame's render arguments, as the scene observed them.
#[derive(Clone, Copy, Debug)]
struct RenderObservation {
    size: PhysicalSize,
    sample_count: u32,
    multisampled: bool,
    generation: u64,
}

/// Everything the scene recorded, split by kind.
#[derive(Default)]
struct SceneHandles {
    renders: Arc<AtomicUsize>,
    setups: Arc<AtomicUsize>,
    teardowns: Arc<AtomicUsize>,
    dropped: Arc<AtomicBool>,
    observations: Arc<Mutex<Vec<RenderObservation>>>,
}

/// A scene that clears the host's target and records the frame's shape.
struct HostScene {
    handles: SceneHandles,
}

impl WgpuScene for HostScene {
    fn setup(&mut self, _cx: &WgpuContext) -> Result<(), RenderError> {
        self.handles.setups.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn render(
        &mut self,
        _cx: &WgpuContext,
        target: &mut WgpuTarget<'_>,
    ) -> Result<(), RenderError> {
        self.handles.renders.fetch_add(1, Ordering::SeqCst);
        lock(&self.handles.observations).push(RenderObservation {
            size: target.size,
            sample_count: target.sample_count,
            multisampled: target.resolve_target.is_some(),
            generation: target.generation,
        });
        // A real pass: at more than one sample this exercises the resolve
        // into the imported single-sample host surface.
        let _pass = target
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("host target test pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: target.view,
                    resolve_target: target.resolve_target,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.05,
                            g: 0.06,
                            b: 0.08,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                    depth_slice: None,
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        Ok(())
    }

    fn teardown(&mut self) {
        self.handles.teardowns.fetch_add(1, Ordering::SeqCst);
    }
}

impl Drop for HostScene {
    fn drop(&mut self) {
        self.handles.dropped.store(true, Ordering::SeqCst);
    }
}

/// What one worker emitted, split by kind.
#[derive(Default)]
struct Observed {
    stats: Mutex<Vec<RenderStats>>,
    errors: Mutex<Vec<RenderError>>,
    /// Frames delivered through the worker's stage 1 outlet (stage 2 uses
    /// the host's pool instead, so this stays zero).
    frames: AtomicUsize,
}

/// One spawned stage 2 viewport and everything its test observes.
struct HostRig {
    domain: WgpuDeviceDomain,
    handle: WgpuHandle,
    targets: Arc<MockTargets>,
    observed: Arc<Observed>,
    scene: SceneHandles,
}

impl HostRig {
    /// Sends one clock tick and, when the worker has demand, waits until it
    /// took it, so ticks are never folded into an unprocessed turn.
    fn tick(&self, now: f64) {
        let before = self.handle.progress();
        let needed = self.domain.needs_tick();
        self.domain.tick(now, 1.0 / 120.0);
        if needed {
            wait_for("the worker to take the tick", || {
                self.handle.progress() > before
            });
        }
    }

    /// The latest stats snapshot, if any.
    fn stats(&self) -> Option<RenderStats> {
        lock(&self.observed.stats).last().copied()
    }

    /// Waits for a stats snapshot matching `condition`.
    fn wait_stats(&self, what: &str, condition: impl Fn(&RenderStats) -> bool) -> RenderStats {
        wait_for(what, || self.stats().is_some_and(|stats| condition(&stats)));
        self.stats().expect("a stats snapshot after the wait")
    }

    /// The errors the worker reported.
    fn errors(&self) -> Vec<RenderError> {
        lock(&self.observed.errors).clone()
    }

    /// Shuts the worker down and waits for its scene to drop.
    fn shutdown(&self) {
        self.handle.shutdown();
        wait_for("worker shutdown", || {
            self.scene.dropped.load(Ordering::SeqCst)
        });
    }
}

/// Spawns one stage 2 viewport over an IOSurface pool of `slot_count` slots
/// at `size`, with the worker negotiating `sample_count`.
fn spawn_rig(size: PhysicalSize, slot_count: usize, sample_count: u32) -> HostRig {
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        target: TargetPreference {
            sample_count,
            ..Default::default()
        },
        recovery: RecoveryOptions {
            max_attempts: 3,
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(40),
        },
        ..Default::default()
    });
    let targets = Arc::new(MockTargets::new(size, slot_count));
    let observed = Arc::new(Observed::default());
    let frame_sink: FrameSink = {
        let observed = observed.clone();
        Arc::new(move |_| {
            observed.frames.fetch_add(1, Ordering::SeqCst);
        })
    };
    let event_sink: EventSink = {
        let observed = observed.clone();
        Arc::new(move |event| match event {
            RenderEvent::Error(error) => lock(&observed.errors).push(error),
            RenderEvent::Stats(stats) => lock(&observed.stats).push(stats),
            _ => {}
        })
    };
    let scene = HostScene {
        handles: SceneHandles::default(),
    };
    let scene_handles = SceneHandles {
        renders: scene.handles.renders.clone(),
        setups: scene.handles.setups.clone(),
        teardowns: scene.handles.teardowns.clone(),
        dropped: scene.handles.dropped.clone(),
        observations: scene.handles.observations.clone(),
    };
    let handle = domain.spawn_with_targets(
        scene,
        FrameOutlet::new(frame_sink),
        event_sink,
        Some(targets.clone() as Arc<dyn Targets>),
    );
    handle.resize(size);
    HostRig {
        domain,
        handle,
        targets,
        observed,
        scene: scene_handles,
    }
}

#[test]
fn host_owned_targets_render_and_cache_their_imports() {
    let size = PhysicalSize::new(64, 48);
    let rig = spawn_rig(size, 2, 1);
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    for _ in 0..4 {
        rig.tick(now);
        now += 1.0 / 120.0;
    }
    wait_for("three submitted host frames", || {
        rig.targets.submissions().len() >= 3
    });
    let stats = rig.wait_stats("three displayed host frames", |stats| stats.displayed >= 3);
    assert_eq!(stats.generation, 1);
    assert_eq!(stats.present_mode, PresentMode::IoSurface);
    assert_eq!(stats.readback_bytes, 0);
    assert_eq!(stats.target, size);
    assert_eq!(
        stats.target_bytes,
        u64::from(size.width) * u64::from(size.height) * 4
    );
    assert_eq!(stats.pool_slots, 2);
    assert!(stats.pool_in_flight <= 2);
    let submissions = rig.targets.submissions();
    for submission in &submissions {
        assert_eq!(submission.size, size);
        assert_eq!(submission.generation, 1);
        assert_eq!(submission.completion, TargetCompletion::ready(1));
    }
    let mut imported = rig.targets.imported_slots(1);
    let import_count = imported.len();
    imported.sort_unstable();
    imported.dedup();
    assert_eq!(
        import_count,
        imported.len(),
        "a slot is imported at most once per pool generation"
    );
    assert!(
        submissions.len() > imported.len(),
        "slots are reused across frames: {submissions:?}"
    );
    assert_eq!(
        rig.targets.handle_calls(),
        import_count,
        "every import came from a cache miss"
    );
    assert_eq!(
        rig.observed.frames.load(Ordering::SeqCst),
        0,
        "stage 2 presents through the host's pool, not the worker outlet"
    );
    assert!(
        rig.scene.renders.load(Ordering::SeqCst) >= 3,
        "the scene recorded the submitted frames"
    );
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
    assert_eq!(
        rig.targets.total_outstanding(),
        0,
        "shutdown released every host slot"
    );
}

#[test]
fn a_multisampled_host_target_resolves_into_the_imported_surface() {
    let size = PhysicalSize::new(32, 32);
    let rig = spawn_rig(size, 2, 4);
    // The host grants a single-sampled IOSurface even though the worker
    // negotiated a four-sample render pass. The description's sample count
    // must not clobber the worker's grant.
    assert_eq!(
        rig.targets.description().sample_count,
        1,
        "an IOSurface host pool is always single-sampled"
    );
    rig.handle.set_continuous(true);
    rig.tick(0.0);
    rig.tick(1.0 / 120.0);
    wait_for("a submitted host frame", || {
        !rig.targets.submissions().is_empty()
    });
    rig.wait_stats("the frame presented", |stats| stats.displayed >= 1);
    assert!(
        rig.errors().is_empty(),
        "the MSAA resolve must record without validation errors: {:?}",
        rig.errors()
    );
    let observations = lock(&rig.scene.observations);
    let observed = observations.last().expect("a rendered frame");
    assert_eq!(observed.size, size);
    assert_eq!(
        observed.sample_count, 4,
        "the render pass follows the worker's negotiated sample count"
    );
    assert!(
        observed.multisampled,
        "a four-sample target resolves into the single-sample surface"
    );
    assert_eq!(
        rig.targets.submissions()[0].size,
        size,
        "the host surface is the single-sample resolve destination"
    );
    drop(observations);
    rig.shutdown();
}

#[test]
fn a_host_pool_resize_reimports_the_new_extent() {
    let first = PhysicalSize::new(32, 24);
    let rig = spawn_rig(first, 2, 1);
    rig.handle.set_continuous(true);
    let now = std::cell::Cell::new(0.0);
    for _ in 0..2 {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
    }
    wait_for("two frames of the first extent", || {
        rig.targets
            .submissions()
            .iter()
            .filter(|submission| submission.size == first)
            .count()
            >= 2
    });
    // Settle the worker before sampling its imports: a tick still in flight
    // could otherwise import another first-extent surface after the count.
    rig.wait_stats("two displayed frames of the first extent", |stats| {
        stats.target == first && stats.displayed >= 2
    });
    rig.handle.set_continuous(false);
    wait_for("the viewport to settle clean", || !rig.domain.needs_tick());
    let imports_before = rig.targets.handle_calls();
    let mut old_slots = rig.targets.imported_slots(1);
    old_slots.sort_unstable();
    old_slots.dedup();
    assert_eq!(
        imports_before,
        old_slots.len(),
        "one import per distinct slot before the resize"
    );

    let second = PhysicalSize::new(48, 36);
    rig.targets.resize(second);
    rig.handle.resize(second);
    rig.handle.set_continuous(true);
    wait_for("two frames at the new extent", || {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        rig.targets
            .submissions()
            .iter()
            .filter(|submission| submission.size == second)
            .count()
            >= 2
    });
    let mut new_imports = rig.targets.imported_slots(2);
    let new_import_count = new_imports.len();
    new_imports.sort_unstable();
    new_imports.dedup();
    assert!(
        !new_imports.is_empty(),
        "the new extent imported the host's surfaces"
    );
    assert_eq!(
        new_import_count,
        new_imports.len(),
        "the new generation imports each slot's surface once"
    );
    assert_eq!(
        rig.targets.handle_calls(),
        imports_before + new_import_count,
        "the new pool generation re-imports the new extent's surfaces"
    );
    let stats = rig.wait_stats("stats at the new extent", |stats| {
        stats.target == second && stats.displayed >= 3
    });
    assert_eq!(stats.pool_slots, 2);
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
}

#[test]
fn an_exhausted_host_pool_defers_the_tick_and_renders_once_a_slot_frees() {
    let size = PhysicalSize::new(24, 24);
    let rig = spawn_rig(size, 2, 1);
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    rig.tick(now);
    wait_for("the first host frame", || {
        !rig.targets.submissions().is_empty()
    });

    // Exhaust the pool: every acquire reports busy while the pool is
    // blocked, so the worker must keep the tick owed. One tick records the
    // skip; the next closes a diagnostic second that reports it.
    rig.targets.set_blocked(true);
    let submitted = rig.targets.submissions().len();
    now += 1.1;
    rig.tick(now);
    now += 1.1;
    rig.tick(now);
    let stats = rig.wait_stats("a busy tick", |stats| stats.skipped_busy >= 1);
    assert!(stats.skipped_busy >= 1);
    assert_eq!(
        rig.targets.submissions().len(),
        submitted,
        "a blocked pool submits nothing"
    );

    // Freeing a slot renders the owed frame without waiting for the next
    // vsync: the completion poll retries it.
    rig.targets.set_blocked(false);
    wait_for("the owed frame after the pool frees a slot", || {
        rig.targets.submissions().len() > submitted
    });
    rig.shutdown();
}

#[test]
fn host_targets_recover_after_a_device_loss() {
    let size = PhysicalSize::new(32, 32);
    let rig = spawn_rig(size, 2, 1);
    rig.handle.set_continuous(true);
    let now = std::cell::Cell::new(0.0);
    wait_for("two frames of the first device", || {
        rig.tick(now.get());
        now.set(now.get() + 0.5);
        rig.stats()
            .is_some_and(|stats| stats.generation == 1 && stats.displayed >= 2)
    });
    let imports_before = rig.targets.handle_calls();
    let releases_before = rig.targets.released();

    assert!(rig.domain.force_device_lost());
    wait_for_at_most(
        "a frame of the recovered device",
        Duration::from_secs(5),
        || {
            rig.tick(now.get());
            now.set(now.get() + 0.5);
            rig.targets
                .submissions()
                .iter()
                .any(|submission| submission.completion.source_generation >= 2)
        },
    );
    let stats = rig.wait_stats("stats of the recovered device", |stats| {
        stats.generation >= 2 && stats.displayed >= 1
    });
    assert!(stats.generation >= 2);
    assert!(
        rig.targets.handle_calls() > imports_before,
        "the new device re-imports the host's IOSurfaces"
    );
    wait_for("the old generation's leases to return", || {
        rig.targets.outstanding(1) == 0
    });
    assert!(
        rig.targets.released() >= releases_before,
        "any unsubmitted old-generation target is released, never leaked"
    );
    assert!(rig.scene.setups.load(Ordering::SeqCst) >= 2);
    assert!(
        rig.scene.teardowns.load(Ordering::SeqCst) >= 1,
        "the lost generation was torn down"
    );
    assert!(
        lock(&rig.scene.observations)
            .iter()
            .any(|observation| observation.generation >= 2),
        "the recovered device rendered the host's surfaces"
    );
    rig.shutdown();
    assert_eq!(
        rig.targets.total_outstanding(),
        0,
        "no host slot leaked across the restart and shutdown"
    );
    assert!(
        rig.targets.acquire_calls() > 0,
        "the worker acquired host slots"
    );
}
