//! The stage 2 host-owned target worker tests.
//!
//! Each platform's mock pool hands the worker real host resources — an
//! IOSurface on Apple, a D3D11 shared texture opened as D3D12 on Windows —
//! so the import cache, the MSAA resolve and device recovery run against the
//! same zero-copy path the production host drives. The worker harness
//! (scene, observations, rig) is shared; only the pool and its assertions
//! differ.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use nsh_render_core::{
    EventSink, FrameOutlet, FrameSink, PhysicalSize, PresentMode, RenderError, RenderEvent,
    RenderStats, Targets,
};

use crate::worker::tests::support::wait_for;
use crate::*;

/// Locks a mutex, recovering a poisoned lock: a test assertion that
/// panicked while holding it must not cascade into a second panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// One frame's render arguments, as the scene observed them.
#[derive(Clone, Copy, Debug)]
struct RenderObservation {
    size: PhysicalSize,
    sample_count: u32,
    multisampled: bool,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    generation: u64,
}

/// Everything the scene recorded, split by kind.
#[derive(Default, Clone)]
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
struct HostRig<T> {
    domain: WgpuDeviceDomain,
    handle: WgpuHandle,
    targets: Arc<T>,
    observed: Arc<Observed>,
    scene: SceneHandles,
}

impl<T: Targets + 'static> HostRig<T> {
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

/// Spawns one stage 2 viewport over `targets`, sized `size`.
fn spawn_rig_with_targets<T: Targets + 'static>(
    targets: Arc<T>,
    size: PhysicalSize,
    options: WgpuOptions,
) -> HostRig<T> {
    let domain = WgpuDeviceDomain::new(options);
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
    let scene_handles = scene.handles.clone();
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

/// The recovery bounds the stage 2 tests use: a couple of quick retries.
fn test_options(sample_count: u32) -> WgpuOptions {
    WgpuOptions {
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
    }
}

#[cfg(target_vendor = "apple")]
mod apple {
    use std::{
        ffi::c_void,
        ptr::NonNull,
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    use nsh_render_core::{
        AcquiredTarget, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
        TargetCompletion, TargetDescription, TargetHandle, TargetLease, Targets,
    };
    use objc2_core_foundation::CFRetained;
    use objc2_io_surface::IOSurfaceRef;

    use super::*;
    use crate::present::iosurface::test_surface;
    use crate::worker::tests::support::wait_for_at_most;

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
        /// Like [`MacTargetPool`](nsh_render_macos), the grant is always
        /// single-sampled: an IOSurface has no multisampled storage, so the
        /// worker's negotiated sample count decides the render pass.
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

    /// Spawns one stage 2 viewport over an IOSurface pool of `slot_count`
    /// slots at `size`, with the worker negotiating `sample_count`.
    fn spawn_rig(size: PhysicalSize, slot_count: usize, sample_count: u32) -> HostRig<MockTargets> {
        let targets = Arc::new(MockTargets::new(size, slot_count));
        spawn_rig_with_targets(targets, size, test_options(sample_count))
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
        // negotiated a four-sample render pass. The description's sample
        // count must not clobber the worker's grant.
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
        // Settle the worker before sampling its imports: a tick still in
        // flight could otherwise import another first-extent surface after
        // the count.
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
        // blocked, so the worker must keep the tick owed. One tick records
        // the skip; the next closes a diagnostic second that reports it.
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
}

#[cfg(target_os = "windows")]
mod windows_host {
    use std::sync::atomic::{AtomicU64, Ordering};

    use nsh_render_core::{
        AcquiredTarget, AdapterLuid, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
        TargetCompletion, TargetDescription, TargetHandle, TargetLease, TargetSync, Targets,
    };
    use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE};
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
        D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice,
        ID3D11Device, ID3D11Device5, ID3D11Fence, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIDevice, IDXGIResource1,
    };
    use windows::core::{Interface, PCWSTR};

    use super::*;

    /// The NT-handle access rights the mock exports its textures with.
    const TEXTURE_ACCESS: u32 = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;

    /// One frame submitted back to the mock.
    #[derive(Clone, Copy, Debug)]
    struct Submission {
        generation: u64,
        size: PhysicalSize,
        completion: TargetCompletion,
    }

    /// A generation's textures and their NT handles.
    struct MockGeneration {
        generation: u64,
        size: PhysicalSize,
        textures: Vec<ID3D11Texture2D>,
        handles: Vec<HANDLE>,
        borrowed: Vec<bool>,
    }

    /// The state shared by the mock pool and every lease it hands out.
    struct MockInner {
        device: ID3D11Device,
        produced: ID3D11Fence,
        produced_handle: HANDLE,
        _consumed: ID3D11Fence,
        consumed_handle: HANDLE,
        generation: Mutex<MockGeneration>,
        description: Mutex<TargetDescription>,
        /// Handles of replaced generations, kept open until the mock drops
        /// so an in-flight lease can still complete its open.
        retired: Mutex<Vec<HANDLE>>,
        submissions: Mutex<Vec<Submission>>,
        blocked: AtomicBool,
        acquired: AtomicUsize,
        next_value: AtomicU64,
    }

    // SAFETY: the mock carries only process-wide NT handles, free-threaded
    // D3D11 fences/textures and synchronised state; `Targets` requires
    // `Send + Sync` so the worker thread can hold the pool.
    unsafe impl Send for MockInner {}
    // SAFETY: as above; shared access only reads handles and locked state.
    unsafe impl Sync for MockInner {}

    impl Drop for MockInner {
        fn drop(&mut self) {
            // SAFETY: the mock owns every handle; each is closed once here.
            unsafe {
                for handle in lock(&self.retired).drain(..) {
                    let _ = CloseHandle(handle);
                }
                {
                    let generation = lock(&self.generation);
                    for handle in &generation.handles {
                        let _ = CloseHandle(*handle);
                    }
                }
                let _ = CloseHandle(self.produced_handle);
                let _ = CloseHandle(self.consumed_handle);
            }
        }
    }

    /// A host-owned D3D11 shared-texture pool, as a presenter exposes it
    /// through [`Targets`].
    struct MockTargets {
        inner: Arc<MockInner>,
    }

    impl MockTargets {
        /// A pool at `size` granting `slot_count` slots, on a live D3D11
        /// device (hardware first, WARP as the fallback). `None` where no
        /// D3D11 device exists.
        fn new(size: PhysicalSize, slot_count: usize) -> Option<Self> {
            let device = d3d11_device()?;
            let d3d5: ID3D11Device5 = device.cast().ok()?;
            let mut produced_out: Option<ID3D11Fence> = None;
            // SAFETY: plain shared-fence creation on the live device.
            unsafe { d3d5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut produced_out) }.ok()?;
            let produced = produced_out?;
            // SAFETY: a live shared fence; every right and no name.
            let produced_handle =
                unsafe { produced.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;
            let mut consumed_out: Option<ID3D11Fence> = None;
            // SAFETY: as above.
            unsafe { d3d5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut consumed_out) }.ok()?;
            let consumed = consumed_out?;
            let consumed_handle =
                unsafe { consumed.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null()) }.ok()?;

            let (textures, handles) = build_textures(&device, size, slot_count)?;
            let description = TargetDescription::new(
                1,
                size,
                FrameFormat::Rgba8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                1,
                slot_count,
            );
            Some(Self {
                inner: Arc::new(MockInner {
                    device,
                    produced,
                    produced_handle,
                    _consumed: consumed,
                    consumed_handle,
                    generation: Mutex::new(MockGeneration {
                        generation: 1,
                        size,
                        textures,
                        handles,
                        borrowed: vec![false; slot_count],
                    }),
                    description: Mutex::new(description),
                    retired: Mutex::new(Vec::new()),
                    submissions: Mutex::new(Vec::new()),
                    blocked: AtomicBool::new(false),
                    acquired: AtomicUsize::new(0),
                    next_value: AtomicU64::new(1),
                }),
            })
        }

        /// The adapter both devices must share.
        fn adapter_luid(&self) -> AdapterLuid {
            // SAFETY: COM calls on the live device and adapter.
            let dxgi: IDXGIDevice = self.inner.device.cast().expect("a DXGI device");
            let adapter = unsafe { dxgi.GetAdapter() }.expect("an adapter");
            let desc = unsafe { adapter.GetDesc() }.expect("an adapter description");
            AdapterLuid::new(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart)
        }

        /// Rebuilds the pool at `size`, bumping its generation.
        fn resize(&self, size: PhysicalSize) {
            let count = lock(&self.inner.description).slot_count;
            let Some((textures, handles)) = build_textures(&self.inner.device, size, count) else {
                return;
            };
            let mut generation = lock(&self.inner.generation);
            let next = generation.generation + 1;
            let old_handles = std::mem::replace(&mut generation.handles, handles);
            generation.textures = textures;
            generation.borrowed = vec![false; count];
            generation.generation = next;
            generation.size = size;
            drop(generation);
            // The worker's own queue orders the next open after its last
            // submission; keeping the handles alive until `Drop` makes a
            // late open of the old generation harmless.
            lock(&self.inner.retired).extend(old_handles);
            let mut description = lock(&self.inner.description);
            description.pool_generation = next;
            description.size = size;
        }

        /// Controls whether the pool reports itself exhausted.
        fn set_blocked(&self, blocked: bool) {
            self.inner.blocked.store(blocked, Ordering::Release);
        }

        /// The frames submitted back, in order.
        fn submissions(&self) -> Vec<Submission> {
            lock(&self.inner.submissions).clone()
        }

        /// How often the worker asked for a slot.
        fn acquire_calls(&self) -> usize {
            self.inner.acquired.load(Ordering::SeqCst)
        }

        /// Whether the D3D11 `produced` fence reached `value`: the worker's
        /// D3D12 signal crossed to the host device.
        fn produced_reaches(&self, value: u64) -> bool {
            // SAFETY: a completed-value query on the live shared fence.
            unsafe { self.inner.produced.GetCompletedValue() >= value }
        }
    }

    impl Targets for MockTargets {
        fn description(&self) -> TargetDescription {
            *lock(&self.inner.description)
        }

        fn acquire(&self) -> Option<AcquiredTarget> {
            self.inner.acquired.fetch_add(1, Ordering::SeqCst);
            if self.inner.blocked.load(Ordering::Acquire) {
                return None;
            }
            let mut generation = lock(&self.inner.generation);
            let slot = generation.borrowed.iter().position(|borrowed| !borrowed)?;
            generation.borrowed[slot] = true;
            let number = generation.generation;
            let size = generation.size;
            let texture_handle = generation.handles[slot];
            drop(generation);
            let value = self.inner.next_value.fetch_add(1, Ordering::SeqCst);
            Some(AcquiredTarget::new(
                number,
                slot,
                size,
                Box::new(MockLease {
                    inner: self.inner.clone(),
                    slot,
                    generation: number,
                    size,
                    value,
                    texture_handle,
                }),
            ))
        }
    }

    /// One slot's lease: reports the shared handles and records the frame.
    struct MockLease {
        inner: Arc<MockInner>,
        slot: usize,
        generation: u64,
        size: PhysicalSize,
        value: u64,
        texture_handle: HANDLE,
    }

    // SAFETY: the lease carries a process-wide NT handle and shared state;
    // nothing in it is thread-affine. `TargetLease` requires `Send`.
    unsafe impl Send for MockLease {}

    impl MockLease {
        /// Returns the slot to its own generation, if that slot still exists.
        fn finish(&self) {
            let mut generation = lock(&self.inner.generation);
            if generation.generation == self.generation
                && let Some(borrowed) = generation.borrowed.get_mut(self.slot)
            {
                *borrowed = false;
            }
        }
    }

    impl TargetLease for MockLease {
        fn handle(&mut self) -> TargetHandle<'_> {
            TargetHandle::SharedD3d12 {
                texture_handle: self.texture_handle.0,
                produced_fence: self.inner.produced_handle.0,
                consumed_fence: self.inner.consumed_handle.0,
                next_fence_value: self.value,
            }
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
            self.finish();
        }
    }

    /// Creates one shareable D3D11 texture per slot and exports its handle.
    fn build_textures(
        device: &ID3D11Device,
        size: PhysicalSize,
        count: usize,
    ) -> Option<(Vec<ID3D11Texture2D>, Vec<HANDLE>)> {
        let mut textures = Vec::with_capacity(count);
        let mut handles = Vec::with_capacity(count);
        for _ in 0..count {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: size.width.max(1),
                Height: size.height.max(1),
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED).0
                    as u32,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: a valid descriptor and an out pointer.
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.ok()?;
            let texture = texture?;
            let resource: IDXGIResource1 = texture.cast().ok()?;
            // SAFETY: a live shared texture; read/write access, no name.
            let handle =
                unsafe { resource.CreateSharedHandle(None, TEXTURE_ACCESS, PCWSTR::null()) }
                    .ok()?;
            textures.push(texture);
            handles.push(handle);
        }
        Some((textures, handles))
    }

    /// A live D3D11 device, hardware first and WARP as the fallback.
    fn d3d11_device() -> Option<ID3D11Device> {
        for driver in [D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP] {
            let mut device: Option<ID3D11Device> = None;
            // SAFETY: a plain device creation with a valid out pointer.
            let created = unsafe {
                D3D11CreateDevice(
                    None,
                    driver,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    None,
                )
            };
            if created.is_ok() && device.is_some() {
                return device;
            }
        }
        None
    }

    /// The `GENERIC_ALL` access the shared fences are exported with.
    /// Spawns one stage 2 viewport over a D3D11 shared-texture pool, pinned
    /// to the mock's adapter so the worker's D3D12 device can open the
    /// handles.
    fn spawn_rig(
        size: PhysicalSize,
        slot_count: usize,
        sample_count: u32,
    ) -> Option<HostRig<MockTargets>> {
        let targets = Arc::new(MockTargets::new(size, slot_count)?);
        let mut options = test_options(sample_count);
        options.adapter = Some(targets.adapter_luid());
        Some(spawn_rig_with_targets(targets, size, options))
    }

    #[test]
    fn windows_host_targets_render_through_shared_textures() {
        let size = PhysicalSize::new(64, 48);
        let Some(rig) = spawn_rig(size, 2, 1) else {
            return;
        };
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
        assert_eq!(stats.present_mode, PresentMode::SharedTexture);
        assert_eq!(stats.readback_bytes, 0);
        assert_eq!(stats.target, size);
        assert_eq!(
            stats.target_bytes,
            u64::from(size.width) * u64::from(size.height) * 4
        );
        assert_eq!(stats.pool_slots, 2);
        let submissions = rig.targets.submissions();
        for submission in &submissions {
            assert_eq!(submission.size, size);
            assert_eq!(submission.generation, 1);
            assert!(
                matches!(submission.completion.sync, TargetSync::FenceValue(_)),
                "a Windows target reports the produced fence value"
            );
            assert_eq!(submission.completion.source_generation, 1);
        }
        assert!(
            submissions.windows(2).all(|pair| {
                match (pair[0].completion.sync, pair[1].completion.sync) {
                    (TargetSync::FenceValue(a), TargetSync::FenceValue(b)) => b > a,
                    _ => false,
                }
            }),
            "each submitted frame gets a fresh produced value"
        );
        // The D3D12 signal crossed to the mock's D3D11 fence: the real
        // cross-API synchronisation, not just the worker's bookkeeping.
        let last = submissions
            .iter()
            .filter_map(|submission| match submission.completion.sync {
                TargetSync::FenceValue(value) => Some(value),
                _ => None,
            })
            .max()
            .expect("a produced fence value");
        wait_for("the produced fence to reach the last frame", || {
            rig.targets.produced_reaches(last)
        });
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
        assert!(rig.targets.acquire_calls() > 0);
        rig.shutdown();
    }

    #[test]
    fn a_multisampled_windows_host_target_resolves_into_the_shared_texture() {
        let size = PhysicalSize::new(32, 32);
        let Some(rig) = spawn_rig(size, 2, 4) else {
            return;
        };
        assert_eq!(
            rig.targets.description().sample_count,
            1,
            "a D3D11 shared-texture host pool is always single-sampled"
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
            "a four-sample target resolves into the single-sample shared texture"
        );
        drop(observations);
        rig.shutdown();
    }

    #[test]
    fn an_exhausted_windows_host_pool_defers_the_tick() {
        let size = PhysicalSize::new(24, 24);
        let Some(rig) = spawn_rig(size, 2, 1) else {
            return;
        };
        rig.handle.set_continuous(true);
        let mut now = 0.0;
        rig.tick(now);
        wait_for("the first host frame", || {
            !rig.targets.submissions().is_empty()
        });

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

        rig.targets.set_blocked(false);
        wait_for("the owed frame after the pool frees a slot", || {
            rig.targets.submissions().len() > submitted
        });
        rig.shutdown();
    }

    #[test]
    fn a_windows_host_pool_resize_reimports_the_new_extent() {
        let first = PhysicalSize::new(32, 24);
        let Some(rig) = spawn_rig(first, 2, 1) else {
            return;
        };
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
        rig.wait_stats("two displayed frames of the first extent", |stats| {
            stats.target == first && stats.displayed >= 2
        });
        rig.handle.set_continuous(false);
        wait_for("the viewport to settle clean", || !rig.domain.needs_tick());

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
        let stats = rig.wait_stats("stats at the new extent", |stats| {
            stats.target == second && stats.displayed >= 3
        });
        assert_eq!(stats.pool_slots, 2);
        assert!(
            rig.targets
                .submissions()
                .iter()
                .any(|submission| submission.generation == 2),
            "the new pool generation submitted at the new extent"
        );
        assert!(rig.errors().is_empty(), "{:?}", rig.errors());
        rig.shutdown();
    }
}
