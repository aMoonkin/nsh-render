use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use super::*;
use crate::{AttachedView, FrameClock, Renderer, SourceCapabilities, ViewBinding};

const WIDTH: u32 = 2;
const HEIGHT: u32 = 2;
const ROW_BYTES: u32 = WIDTH * 4;

/// A cloneable summary of what a lease submitted, so tests can inspect it
/// after the completion (which owns a possible sync fd) is dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SubmittedSync {
    Ready,
    #[cfg(target_os = "windows")]
    Fence(u64),
    #[cfg(target_os = "linux")]
    SyncFd,
}

impl From<&TargetSync> for SubmittedSync {
    fn from(sync: &TargetSync) -> Self {
        match sync {
            TargetSync::Ready => Self::Ready,
            #[cfg(target_os = "windows")]
            TargetSync::FenceValue(value) => Self::Fence(*value),
            #[cfg(target_os = "linux")]
            TargetSync::SyncFd(_) => Self::SyncFd,
        }
    }
}

/// One submitted frame, reduced to cloneable data.
#[derive(Clone)]
struct Submitted {
    source_generation: u64,
    sync: SubmittedSync,
    pixels: Vec<u8>,
}

/// The state a [`TestPool`] shares with the leases it hands out.
struct PoolState {
    description: Mutex<TargetDescription>,
    free: Mutex<Vec<bool>>,
    submitted: Mutex<Vec<Submitted>>,
    released: AtomicUsize,
}

impl PoolState {
    fn new(slot_count: usize) -> Self {
        Self {
            description: Mutex::new(TargetDescription::new(
                1,
                PhysicalSize::new(WIDTH, HEIGHT),
                FrameFormat::Rgba8,
                ColorSpace::Srgb,
                AlphaMode::Opaque,
                1,
                slot_count,
            )),
            free: Mutex::new(vec![true; slot_count]),
            submitted: Mutex::new(Vec::new()),
            released: AtomicUsize::new(0),
        }
    }
}

/// A pool over CPU-pixel slots, enough to exercise the whole contract.
struct TestPool {
    state: Arc<PoolState>,
}

impl TestPool {
    fn new(slot_count: usize) -> Self {
        Self {
            state: Arc::new(PoolState::new(slot_count)),
        }
    }

    fn bump_generation(&self) {
        self.state
            .description
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pool_generation += 1;
    }

    fn submitted(&self) -> Vec<Submitted> {
        self.state
            .submitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn released(&self) -> usize {
        self.state.released.load(Ordering::Acquire)
    }
}

impl Targets for TestPool {
    fn description(&self) -> TargetDescription {
        *self
            .state
            .description
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn acquire(&self) -> Option<AcquiredTarget> {
        let slot = {
            let mut free = self.state.free.lock().unwrap_or_else(|e| e.into_inner());
            let slot = free.iter().position(|is_free| *is_free)?;
            free[slot] = false;
            slot
        };
        let description = self.description();
        Some(AcquiredTarget::new(
            description.pool_generation,
            slot,
            description.size,
            Box::new(TestLease {
                state: Arc::clone(&self.state),
                slot,
                bytes: vec![0; (ROW_BYTES * HEIGHT) as usize],
            }),
        ))
    }
}

/// One slot's lease: it owns the pixels the source writes and reports back
/// through the shared pool state.
struct TestLease {
    state: Arc<PoolState>,
    slot: usize,
    bytes: Vec<u8>,
}

impl TargetLease for TestLease {
    fn handle(&mut self) -> TargetHandle<'_> {
        TargetHandle::CpuPixels {
            bytes: &mut self.bytes,
            padded_bytes_per_row: ROW_BYTES,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        self.state
            .submitted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(Submitted {
                source_generation: completion.source_generation,
                sync: SubmittedSync::from(&completion.sync),
                pixels: self.bytes.clone(),
            });
        self.state.free.lock().unwrap_or_else(|e| e.into_inner())[self.slot] = true;
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.state.released.fetch_add(1, Ordering::AcqRel);
        self.state.free.lock().unwrap_or_else(|e| e.into_inner())[self.slot] = true;
    }
}

#[test]
fn submitting_reports_the_completion_and_never_releases() {
    let pool = TestPool::new(1);
    let target = pool.acquire().expect("the slot is free");
    assert_eq!(target.pool_generation(), 1);
    assert_eq!(target.slot_index(), 0);
    assert_eq!(target.size(), PhysicalSize::new(WIDTH, HEIGHT));

    let completion = TargetCompletion::ready(7);
    target.submit(completion).expect("the lease submits");

    assert_eq!(pool.released(), 0, "a submitted target is not released");
    let submitted = pool.submitted();
    assert_eq!(submitted.len(), 1);
    assert_eq!(submitted[0].source_generation, 7);
    assert_eq!(submitted[0].sync, SubmittedSync::Ready);
    // The submitted slot is available again.
    assert!(pool.acquire().is_some());
}

#[test]
fn dropping_an_unsubmitted_target_releases_its_slot() {
    let pool = TestPool::new(1);
    {
        let target = pool.acquire().expect("the slot is free");
        assert_eq!(target.slot_index(), 0);
        // Dropped without submit: the frame was abandoned.
    }
    assert_eq!(pool.released(), 1);
    assert!(pool.submitted().is_empty());
    let again = pool.acquire().expect("the released slot is reusable");
    assert_eq!(again.slot_index(), 0);
}

#[test]
fn cpu_pixel_writes_survive_into_submit() {
    let pool = TestPool::new(1);
    let mut target = pool.acquire().expect("the slot is free");
    {
        // On a target with only the CPU variant the wildcard is
        // unreachable; the allow keeps the same test compiling everywhere.
        #[allow(unreachable_patterns)]
        let (bytes, padded_bytes_per_row) = match target.handle() {
            TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } => (bytes, padded_bytes_per_row),
            _ => panic!("a test pool hands out CPU pixels"),
        };
        assert_eq!(padded_bytes_per_row, ROW_BYTES);
        assert_eq!(bytes.len(), (ROW_BYTES * HEIGHT) as usize);
        bytes[0] = 0xab;
        bytes[1] = 0xcd;
        let last = bytes.len() - 1;
        bytes[last] = 0xef;
    }
    target
        .submit(TargetCompletion::ready(1))
        .expect("the lease submits");

    let submitted = pool.submitted();
    let pixels = &submitted[0].pixels;
    assert_eq!(pixels[0], 0xab);
    assert_eq!(pixels[1], 0xcd);
    assert_eq!(pixels[pixels.len() - 1], 0xef);
}

#[test]
fn an_exhausted_pool_hands_out_nothing_until_a_slot_returns() {
    let pool = TestPool::new(2);
    let first_slot;
    {
        let first = pool.acquire().expect("one slot is free");
        let second = pool.acquire().expect("two slots are free");
        first_slot = first.slot_index();
        assert_ne!(first.slot_index(), second.slot_index());
        assert!(pool.acquire().is_none(), "both slots are held");

        first
            .submit(TargetCompletion::ready(1))
            .expect("the lease submits");
        let third = pool.acquire().expect("the submitted slot is free again");
        assert_eq!(third.slot_index(), first_slot);
        // `second` and `third` drop unused at the end of this scope.
    }
    assert_eq!(pool.released(), 2);
    assert!(pool.acquire().is_some(), "both released slots are reusable");
}

#[test]
fn a_generation_bump_reaches_the_description_and_new_targets() {
    let pool = TestPool::new(1);
    let before = pool.acquire().expect("the slot is free");
    assert_eq!(before.pool_generation(), 1);
    assert_eq!(pool.description().pool_generation, 1);
    drop(before);

    pool.bump_generation();
    assert_eq!(pool.description().pool_generation, 2);
    let after = pool.acquire().expect("the slot is free");
    assert_eq!(after.pool_generation(), 2);
}

#[test]
fn bytes_per_target_counts_every_sample() {
    let r8 = TargetDescription::new(
        1,
        PhysicalSize::new(320, 240),
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
        AlphaMode::Opaque,
        1,
        3,
    );
    assert_eq!(r8.bytes_per_target(), 320u64 * 240 * 4);

    let hdr = TargetDescription::new(
        1,
        PhysicalSize::new(320, 240),
        FrameFormat::Rgba16Float,
        ColorSpace::Hdr,
        AlphaMode::Premultiplied,
        4,
        3,
    );
    assert_eq!(hdr.bytes_per_target(), 320u64 * 240 * 8 * 4);
}

#[test]
fn target_hint_builders_override_every_field() {
    let hint = TargetHint::new(FrameFormat::Rgba8, ColorSpace::Srgb, AlphaMode::Opaque, 3)
        .with_format(FrameFormat::Bgra8)
        .with_color_space(ColorSpace::Hdr)
        .with_alpha(AlphaMode::Premultiplied)
        .with_slot_count(6);
    assert_eq!(
        hint,
        TargetHint::new(
            FrameFormat::Bgra8,
            ColorSpace::Hdr,
            AlphaMode::Premultiplied,
            6
        )
    );
}

#[test]
fn target_completion_constructors_report_their_sync() {
    let ready = TargetCompletion::ready(3);
    assert_eq!(ready.source_generation, 3);
    assert!(matches!(ready.sync, TargetSync::Ready));

    #[cfg(target_os = "windows")]
    {
        let fence = TargetCompletion::fence(3, 9);
        assert_eq!(fence.source_generation, 3);
        assert!(matches!(fence.sync, TargetSync::FenceValue(9)));
    }

    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let fd = stream.as_fd().try_clone_to_owned().unwrap();
        let completion = TargetCompletion::sync_fd(3, fd);
        assert_eq!(completion.source_generation, 3);
        assert!(matches!(completion.sync, TargetSync::SyncFd(_)));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_dmabuf_target_handle_reports_its_planes_and_modifier() {
    use std::os::fd::AsFd;
    let (stream, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let fd = stream.as_fd().try_clone_to_owned().unwrap();
    let handle = TargetHandle::DmaBuf {
        planes: [
            Some(TargetDmaBufPlane {
                fd: fd.as_fd(),
                offset: 0,
                stride: 16,
            }),
            None,
            None,
            None,
        ],
        plane_count: 1,
        modifier: 0x1234,
    };
    match &handle {
        TargetHandle::DmaBuf {
            planes,
            plane_count,
            modifier,
        } => {
            assert_eq!(*plane_count, 1);
            assert_eq!(*modifier, 0x1234);
            let plane = planes[0].expect("the first plane");
            assert_eq!(plane.offset, 0);
            assert_eq!(plane.stride, 16);
        }
        _ => panic!("expected a DMA-BUF handle"),
    }
    let text = format!("{handle:?}");
    assert!(text.contains("DmaBuf"), "{text}");
    assert!(text.contains("plane_count: 1"), "{text}");
    assert!(text.contains("modifier: 4660"), "{text}");
}

#[test]
fn the_handle_debug_output_names_no_pixel_bytes() {
    let mut pixels = vec![0x7eu8; 4];
    let handle = TargetHandle::CpuPixels {
        bytes: &mut pixels,
        padded_bytes_per_row: 4,
    };
    let text = format!("{handle:?}");
    assert!(text.contains("CpuPixels"));
    assert!(text.contains("len: 4"));
    assert!(
        !text.contains("126"),
        "the pixel bytes never reach the diagnostics: {text}"
    );
}

#[test]
fn an_acquired_target_is_send() {
    fn assert_send<T: Send>() {}
    assert_send::<AcquiredTarget>();
    assert_send::<TargetDescription>();
    assert_send::<TargetCompletion>();
}

#[test]
fn an_acquired_target_debug_names_its_slot() {
    let pool = TestPool::new(1);
    let target = pool.acquire().expect("the slot is free");
    let text = format!("{target:?}");
    assert!(text.contains("AcquiredTarget"), "{text}");
    assert!(text.contains("pool_generation: 1"), "{text}");
    assert!(text.contains("slot_index: 0"), "{text}");
    assert!(
        text.contains("size: PhysicalSize"),
        "the extent is reported: {text}"
    );
}

/// A source that overrides every hint input: the default `target_hint`
/// derives the shape from `capabilities` and the depth from `outlet_credits`.
struct Hinted;

impl Renderer for Hinted {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities::iosurface()
            .with_format(FrameFormat::Rgba16Float)
            .with_color_space(ColorSpace::Hdr)
            .with_alpha(AlphaMode::Premultiplied)
    }

    fn clock(&self) -> FrameClock {
        FrameClock::Pushing
    }

    fn attach(&self, _view: ViewBinding) -> AttachedView {
        unreachable!("the test never attaches")
    }

    fn outlet_credits(&self) -> usize {
        5
    }
}

#[test]
fn the_default_target_hint_matches_capabilities_and_credits() {
    let source = Hinted;
    let capabilities = source.capabilities();
    let hint = source.target_hint();
    assert_eq!(hint.format, capabilities.format);
    assert_eq!(hint.color_space, capabilities.color_space);
    assert_eq!(hint.alpha, capabilities.alpha);
    assert_eq!(hint.slot_count, source.outlet_credits());
    assert_eq!(
        hint,
        TargetHint::new(
            FrameFormat::Rgba16Float,
            ColorSpace::Hdr,
            AlphaMode::Premultiplied,
            5
        )
    );
}
