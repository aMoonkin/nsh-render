//! The vello source through the host's presenter path: a real renderer, a
//! real frame, accepted by the same gated sink the platform hosts build.

#![cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "windows",
    target_os = "linux"
))]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nsh_render::{
    AcquiredTarget, AlphaMode, ColorSpace, EventSink, Frame, FrameDelivery, FrameFormat,
    FrameOutlet, FrameSink, PhysicalSize, RenderError, Renderer, TargetCompletion,
    TargetDescription, TargetHandle, TargetLease, TargetSync, Targets, ViewBinding,
};
use nsh_render_component::gated_frame_sink;
use nsh_vello_source_native::Vello;

/// The frame the sink accepted: its serial, extent and how many bright
/// pixels the presented frame holds (0 where the test does not count them).
type Seen = Arc<Mutex<Option<(u64, PhysicalSize, usize)>>>;

#[test]
fn the_vello_source_presents_through_the_host_path() {
    let size = PhysicalSize::new(160, 100);
    let live = Arc::new(AtomicBool::new(true));
    let seen: Seen = Arc::default();
    let sink: FrameSink = gated_frame_sink(live.clone(), {
        let seen = seen.clone();
        move |delivery: FrameDelivery| {
            #[cfg(target_vendor = "apple")]
            if let Frame::Surface(surface) = &delivery.frame {
                *seen.lock().unwrap() =
                    Some((delivery.serial(), surface.size(), painted_pixels(surface)));
            }
            #[cfg(target_os = "windows")]
            if let Frame::Shared(shared) = &delivery.frame {
                *seen.lock().unwrap() = Some((delivery.serial(), shared.size, 0));
            }
            #[cfg(target_os = "linux")]
            if let Frame::Readback(frame) = &delivery.frame {
                let painted = frame
                    .pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|pixel| pixel[0] > 120 || pixel[1] > 120 || pixel[2] > 120)
                    .count();
                *seen.lock().unwrap() = Some((delivery.serial(), frame.size, painted));
            }
        }
    });
    let attached = Vello.attach(ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_| {}) as EventSink,
        size,
        scale: 1.0,
        targets: None,
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && seen.lock().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(20));
    }
    attached.view.shutdown();
    live.store(false, Ordering::Release);

    let (serial, seen_size, painted) = seen.lock().unwrap().take().expect("a frame within 5 s");
    assert!(serial >= 1, "the outlet stamped the first delivery");
    assert_eq!(seen_size, size, "the frame has the view's physical extent");
    #[cfg(any(target_vendor = "apple", target_os = "linux"))]
    assert!(painted > 0, "the scene is visible in the uploaded frame");
    #[cfg(target_os = "windows")]
    let _ = painted;
}

/// One slot of the mock's stage 2 pool.
struct MockSlot {
    storage: Option<Vec<u8>>,
    padded: u32,
    borrowed: bool,
}

/// The state shared by the mock pool and every lease it hands out.
struct MockInner {
    state: Mutex<MockState>,
    submissions: Mutex<Vec<Submission>>,
}

struct MockState {
    description: TargetDescription,
    slots: Vec<MockSlot>,
}

/// One frame the source submitted to the mock pool.
#[derive(Clone)]
struct Submission {
    size: PhysicalSize,
    source_generation: u64,
    sync_ready: bool,
    pixels: Vec<u8>,
    padded: u32,
}

/// A host-owned CPU-pixel pool, as the macOS/Windows host exposes one.
struct MockTargets {
    inner: Arc<MockInner>,
}

impl MockTargets {
    /// A pool of `slots` BGRA8 slots at `size`, each row padded by `extra`.
    fn new(size: PhysicalSize, slots: usize, extra: u32) -> Self {
        let padded = size.width * 4 + extra;
        let description = TargetDescription::new(
            1,
            size,
            FrameFormat::Bgra8,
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
                submissions: Mutex::new(Vec::new()),
            }),
        }
    }

    fn submissions(&self) -> Vec<Submission> {
        lock(&self.inner.submissions).clone()
    }
}

impl Targets for MockTargets {
    fn description(&self) -> TargetDescription {
        lock(&self.inner.state).description
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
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

/// One slot's lease: exposes the mapped BGRA rows and records the submission.
struct MockLease {
    inner: Arc<MockInner>,
    index: usize,
    generation: u64,
    size: PhysicalSize,
    padded: u32,
    storage: Option<Vec<u8>>,
}

impl MockLease {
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
        self.finish();
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[test]
fn the_vello_source_writes_into_a_stage_two_cpu_pool() {
    let size = PhysicalSize::new(64, 40);
    let extra = 16;
    let targets = Arc::new(MockTargets::new(size, 1, extra));
    let outlet_calls = Arc::new(AtomicUsize::new(0));
    let sink: FrameSink = {
        let outlet_calls = outlet_calls.clone();
        Arc::new(move |_| {
            outlet_calls.fetch_add(1, Ordering::SeqCst);
        })
    };
    let attached = Vello.attach(ViewBinding {
        outlet: FrameOutlet::new(sink),
        events: Arc::new(|_| {}) as EventSink,
        size,
        scale: 1.0,
        targets: Some(targets.clone() as Arc<dyn Targets>),
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && targets.submissions().is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    attached.view.shutdown();
    let submission = targets
        .submissions()
        .into_iter()
        .next()
        .expect("a stage 2 frame within 5 s");

    assert_eq!(submission.size, size, "the frame has the host's extent");
    assert_eq!(
        submission.padded,
        size.width * 4 + extra,
        "the source honours the slot's stride"
    );
    assert_eq!(submission.source_generation, 1);
    assert!(
        submission.sync_ready,
        "Vello finishes synchronously and reports it ready"
    );
    assert_eq!(
        outlet_calls.load(Ordering::SeqCst),
        0,
        "a stage 2 source never touches the stage 1 outlet"
    );

    // Every texel is opaque (the scene paints a background). The background
    // is dark and possibly the only content, so opacity is the reliable
    // invariant; bright shape pixels prove the scene was drawn.
    let width = size.width as usize;
    let height = size.height as usize;
    let stride = submission.padded as usize;
    let mut bright = 0;
    for y in 0..height {
        let row = &submission.pixels[y * stride..y * stride + width * 4];
        for pixel in row.as_chunks::<4>().0 {
            assert_eq!(pixel[3], 255, "the background is opaque");
            // BGRA storage: either the blue or the red channel carries the
            // scene's colour.
            if pixel[0] > 120 || pixel[2] > 120 {
                bright += 1;
            }
        }
        // Padding past the tight row is untouched.
        if y + 1 < height {
            let start = y * stride + width * 4;
            let end = (y + 1) * stride;
            assert!(
                submission.pixels[start..end].iter().all(|byte| *byte == 0),
                "the stride padding of row {y} stays zero"
            );
        }
    }
    assert!(bright > 0, "the scene's shapes reached the host slot");
}

/// Counts the surface's bright pixels by reading the IOSurface back; a test
/// probe, not a presentation path.
#[cfg(target_vendor = "apple")]
fn painted_pixels(surface: &nsh_render::SharedSurface) -> usize {
    use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

    // SAFETY: the renderer keeps the surface alive across the synchronous
    // delivery this runs in.
    let surface = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
    let options = IOSurfaceLockOptions::ReadOnly;
    let mut seed = 0_u32;
    // SAFETY: a live surface, locked read-only for the copy.
    let locked = unsafe { surface.lock(options, &mut seed) };
    assert_eq!(locked, 0, "IOSurface lock failed with {locked}");
    let stride = surface.bytes_per_row();
    let width = surface.width();
    let height = surface.height();
    let base = surface.base_address().as_ptr().cast::<u8>();
    let mut painted = 0;
    // SAFETY: the lock guarantees `stride` readable bytes per row.
    unsafe {
        for row in 0..height {
            let pixels = std::slice::from_raw_parts(base.add(row * stride), width * 4);
            for pixel in pixels.as_chunks::<4>().0 {
                // BGRA8: any channel above the background counts.
                if pixel[0] > 120 || pixel[1] > 120 || pixel[2] > 120 {
                    painted += 1;
                }
            }
        }
        let unlocked = surface.unlock(options, &mut seed);
        assert_eq!(unlocked, 0, "IOSurface unlock failed with {unlocked}");
    }
    painted
}
