//! Stage 2 tests: the software worker writes rasterised pixels straight into
//! a host-owned [`CpuPixels`](nsh_render_core::TargetHandle::CpuPixels) slot
//! instead of delivering a stage 1 readback frame.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, EventSink, FrameFormat, FrameOutlet, FrameSink,
    PhysicalSize, RenderError, TargetCompletion, TargetDescription, TargetHandle, TargetLease,
    TargetSync, Targets, protocol::codes,
};
use nsh_render_runtime::{RenderOptions, Runtime as _, ViewHandle};
use nsh_render_scene::{Frame as DrawFrame, Material, Mesh, Scene, Shading, View};

use crate::runtime::{CpuHandle, CpuRuntime, targets::write_rows};

const IDENTITY: [[f32; 4]; 4] = [
    [1.0, 0.0, 0.0, 0.0],
    [0.0, 1.0, 0.0, 0.0],
    [0.0, 0.0, 1.0, 0.0],
    [0.0, 0.0, 0.0, 1.0],
];

/// A scene painting the whole view opaque red, so every texel is a known
/// colour.
struct RedScene;

impl Scene for RedScene {
    fn frame(&mut self, _view: &View, frame: &mut DrawFrame) -> Result<(), RenderError> {
        // A triangle past the view's corners covers every pixel centre.
        let mesh = Mesh::new(
            &[[-1.0, -1.0, 0.5], [3.0, -1.0, 0.5], [-1.0, 3.0, 0.5]],
            &[],
            &[0, 1, 2],
        );
        frame.draw(
            &mesh,
            &Material {
                base_color: [1.0, 0.0, 0.0, 1.0],
                shading: Shading::Flat,
            },
            IDENTITY,
        );
        Ok(())
    }
}

/// One slot of the mock's pool.
struct MockSlot {
    /// The mapped pixel storage, taken while the slot is leased.
    storage: Option<Vec<u8>>,
    /// The stride the lease reports.
    padded: u32,
    borrowed: bool,
}

/// The state shared by the mock pool and every lease it hands out.
struct MockInner {
    state: Mutex<MockState>,
    blocked: AtomicBool,
    acquire_calls: AtomicUsize,
    released: AtomicUsize,
    submissions: Mutex<Vec<Submission>>,
}

struct MockState {
    description: TargetDescription,
    slots: Vec<MockSlot>,
}

/// One frame submitted back to the mock.
#[derive(Clone)]
struct Submission {
    size: PhysicalSize,
    source_generation: u64,
    sync_ready: bool,
    pixels: Vec<u8>,
    padded: u32,
}

impl Submission {
    /// The tightly packed row bytes, without the padding.
    fn row(&self, y: usize, width: usize) -> &[u8] {
        let start = y * self.padded as usize;
        &self.pixels[start..start + width * 4]
    }
}

/// A host-owned CPU-pixel pool, as a presenter exposes it through
/// [`Targets`].
struct MockTargets {
    inner: Arc<MockInner>,
}

impl MockTargets {
    /// A pool of `slots` slots at `size`, each row padded by `extra` bytes.
    fn new(size: PhysicalSize, format: FrameFormat, slots: usize, extra: u32) -> Self {
        let padded = size.width * 4 + extra;
        let description = TargetDescription::new(
            1,
            size,
            format,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            1,
            slots,
        );
        let storage_len = padded as usize * size.height as usize;
        let slots = (0..slots)
            .map(|_| MockSlot {
                storage: Some(vec![0; storage_len]),
                padded,
                borrowed: false,
            })
            .collect();
        Self {
            inner: Arc::new(MockInner {
                state: Mutex::new(MockState { description, slots }),
                blocked: AtomicBool::new(false),
                acquire_calls: AtomicUsize::new(0),
                released: AtomicUsize::new(0),
                submissions: Mutex::new(Vec::new()),
            }),
        }
    }

    fn set_blocked(&self, blocked: bool) {
        self.inner.blocked.store(blocked, Ordering::Release);
    }

    fn submissions(&self) -> Vec<Submission> {
        lock(&self.inner.submissions).clone()
    }

    fn acquire_calls(&self) -> usize {
        self.inner.acquire_calls.load(Ordering::SeqCst)
    }

    fn released(&self) -> usize {
        self.inner.released.load(Ordering::SeqCst)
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
        let index = state.slots.iter().position(|slot| !slot.borrowed)?;
        let storage = state.slots[index].storage.take()?;
        state.slots[index].borrowed = true;
        let description = state.description;
        let padded = state.slots[index].padded;
        drop(state);
        Some(AcquiredTarget::new(
            description.pool_generation,
            index,
            description.size,
            Box::new(MockLease {
                inner: self.inner.clone(),
                index,
                generation: description.pool_generation,
                size: description.size,
                padded,
                storage: Some(storage),
            }),
        ))
    }
}

/// One slot's lease: exposes the mapped bytes and records the submission.
struct MockLease {
    inner: Arc<MockInner>,
    index: usize,
    generation: u64,
    size: PhysicalSize,
    padded: u32,
    storage: Option<Vec<u8>>,
}

impl MockLease {
    /// Returns the storage and the borrowed bit to its own generation.
    fn finish(mut self) {
        let mut state = lock(&self.inner.state);
        if state.description.pool_generation == self.generation
            && let Some(slot) = state.slots.get_mut(self.index)
        {
            slot.storage = self.storage.take();
            slot.borrowed = false;
        }
    }
}

impl TargetLease for MockLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        match self.storage.as_mut() {
            Some(bytes) => TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row: self.padded,
            },
            None => unreachable!("a leased slot holds its storage"),
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        let this = *self;
        let source_generation = completion.source_generation;
        let sync_ready = matches!(&completion.sync, TargetSync::Ready);
        lock(&this.inner.submissions).push(Submission {
            size: this.size,
            source_generation,
            sync_ready,
            pixels: this.storage.clone().unwrap_or_default(),
            padded: this.padded,
        });
        this.finish();
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.inner.released.fetch_add(1, Ordering::SeqCst);
        self.finish();
    }
}

/// Locks a mutex, recovering a poisoned lock so a failed assertion does not
/// cascade into a second panic.
fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Waits for `condition`, panicking with `what` after five seconds.
fn wait_for(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(condition(), "timed out waiting for {what}");
}

/// One spawned viewport, its mock pool and the stage 1 outlet counter.
struct Rig {
    runtime: CpuRuntime<RedScene>,
    handle: CpuHandle,
    targets: Arc<MockTargets>,
    delivered: Arc<AtomicUsize>,
}

impl Rig {
    fn spawn(targets: Arc<MockTargets>, size: PhysicalSize) -> Self {
        let runtime = CpuRuntime::new(RenderOptions::default());
        let delivered = Arc::new(AtomicUsize::new(0));
        let frames: FrameSink = {
            let delivered = delivered.clone();
            Arc::new(move |_| {
                delivered.fetch_add(1, Ordering::SeqCst);
            })
        };
        let events: EventSink = Arc::new(|_| {});
        let handle = runtime.spawn_with_targets(
            RedScene,
            FrameOutlet::new(frames),
            events,
            Some(targets.clone() as Arc<dyn Targets>),
        );
        handle.resize(size);
        Self {
            runtime,
            handle,
            targets,
            delivered,
        }
    }

    /// Ticks until `condition` holds, sleeping between ticks.
    fn tick_until(&self, condition: impl Fn() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut now = 0.0_f64;
        while Instant::now() < deadline {
            now += 1.0 / 60.0;
            self.runtime.tick(now, 1.0 / 60.0);
            std::thread::sleep(Duration::from_millis(5));
            if condition() {
                return;
            }
        }
        panic!("no {what} within 5 s");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.handle.shutdown();
    }
}

#[test]
fn rgba8_pixels_are_written_directly_into_the_host_slot() {
    let size = PhysicalSize::new(8, 6);
    let targets = Arc::new(MockTargets::new(size, FrameFormat::Rgba8, 2, 16));
    let rig = Rig::spawn(targets, size);
    rig.handle.set_continuous(true);
    rig.tick_until(
        || !rig.targets.submissions().is_empty(),
        "a host submission",
    );

    let submission = rig.targets.submissions().remove(0);
    assert_eq!(submission.size, size);
    assert_eq!(submission.source_generation, 1);
    assert!(
        submission.sync_ready,
        "a CPU frame is ready synchronously, from the software generation"
    );
    assert_eq!(submission.padded, size.width * 4 + 16);
    assert_eq!(
        submission.pixels.len(),
        submission.padded as usize * size.height as usize,
        "the slot keeps its own stride"
    );
    for y in 0..size.height as usize {
        let row = submission.row(y, size.width as usize);
        assert_eq!(
            &row[..4],
            &[255, 0, 0, 255],
            "the first texel of row {y} is opaque red, RGBA order"
        );
        // Padding after each row is untouched.
        let start = y * submission.padded as usize + size.width as usize * 4;
        if y + 1 < size.height as usize {
            let end = start + 16;
            assert!(
                submission.pixels[start..end].iter().all(|byte| *byte == 0),
                "the stride padding of row {y} stays zero"
            );
        }
    }
    assert_eq!(
        rig.delivered.load(Ordering::SeqCst),
        0,
        "stage 2 writes into the host slot, never the stage 1 outlet"
    );
    assert_eq!(
        rig.targets.released(),
        0,
        "the submitted slot was not dropped"
    );
}

#[test]
fn bgra8_pixels_swap_red_and_blue_in_place() {
    let size = PhysicalSize::new(8, 6);
    let targets = Arc::new(MockTargets::new(size, FrameFormat::Bgra8, 2, 8));
    let rig = Rig::spawn(targets, size);
    rig.handle.set_continuous(true);
    rig.tick_until(
        || !rig.targets.submissions().is_empty(),
        "a host submission",
    );

    let submission = rig.targets.submissions().remove(0);
    for y in 0..size.height as usize {
        let row = submission.row(y, size.width as usize);
        assert_eq!(
            &row[..4],
            &[0, 0, 255, 255],
            "row {y} is BGRA (Core Animation's IOSurface layout)"
        );
    }
    assert_eq!(rig.delivered.load(Ordering::SeqCst), 0);
}

#[test]
fn an_exhausted_pool_keeps_the_frame_owed_and_renders_once_a_slot_frees() {
    let size = PhysicalSize::new(8, 6);
    let targets = Arc::new(MockTargets::new(size, FrameFormat::Rgba8, 2, 0));
    let rig = Rig::spawn(targets, size);
    // Not continuous: only the dirty flag can drive the retried frame.
    rig.handle.set_continuous(false);

    rig.targets.set_blocked(true);
    let now = 0.0;
    rig.runtime.tick(now, 1.0 / 60.0);
    wait_for("the worker to try the busy pool", || {
        rig.targets.acquire_calls() >= 1
    });
    std::thread::sleep(Duration::from_millis(20));
    assert!(
        rig.targets.submissions().is_empty(),
        "an exhausted pool submits nothing"
    );
    assert_eq!(
        rig.targets.released(),
        0,
        "no slot was acquired, so none was released"
    );

    // The tick's frame is still owed: the next tick renders it without a
    // continuous-mode or fresh-dirty trigger.
    rig.targets.set_blocked(false);
    rig.tick_until(|| !rig.targets.submissions().is_empty(), "the owed frame");
    assert_eq!(rig.targets.submissions().len(), 1);
}

#[test]
fn an_undersized_mapping_is_rejected_instead_of_panicking() {
    let size = PhysicalSize::new(4, 4);
    let mut bytes = vec![0_u8; size.width as usize * size.height as usize * 4 - 1];
    let pixels = vec![0_u8; size.width as usize * size.height as usize * 4];
    let error = write_rows(
        &mut bytes,
        size.width * 4,
        size,
        &pixels,
        FrameFormat::Rgba8,
    )
    .expect_err("an under-sized mapping is an error");
    assert_eq!(error.code, codes::INVALID_OPERATION);
}

#[test]
fn an_oversized_source_frame_from_a_shrink_resize_is_rejected() {
    // A frame rendered at the old, larger extent must not be copied into a
    // newly shrunk target: its rows are at the old stride, so a per-row copy
    // would shear the image. The exact-length check rejects it.
    let size = PhysicalSize::new(4, 4);
    let mut bytes = vec![0_u8; size.width as usize * size.height as usize * 4];
    let stale = vec![0_u8; 8 * 6 * 4];
    let error = write_rows(&mut bytes, size.width * 4, size, &stale, FrameFormat::Rgba8)
        .expect_err("a source frame larger than the granted extent is an error");
    assert_eq!(error.code, codes::INVALID_OPERATION);
    assert!(
        bytes.iter().all(|byte| *byte == 0),
        "a rejected frame writes nothing into the target"
    );
}

#[test]
fn a_source_without_targets_presents_through_stage_one() {
    let size = PhysicalSize::new(8, 6);
    let runtime = CpuRuntime::<RedScene>::new(RenderOptions::default());
    let delivered = Arc::new(AtomicUsize::new(0));
    let frames: FrameSink = {
        let delivered = delivered.clone();
        Arc::new(move |_| {
            delivered.fetch_add(1, Ordering::SeqCst);
        })
    };
    let events: EventSink = Arc::new(|_| {});
    let handle = runtime.spawn(RedScene, FrameOutlet::new(frames), events);
    handle.resize(size);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut now = 0.0_f64;
    while Instant::now() < deadline && delivered.load(Ordering::SeqCst) == 0 {
        now += 1.0 / 60.0;
        runtime.tick(now, 1.0 / 60.0);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(
        delivered.load(Ordering::SeqCst) > 0,
        "an unattached source keeps the stage 1 readback path"
    );
    handle.shutdown();
}
