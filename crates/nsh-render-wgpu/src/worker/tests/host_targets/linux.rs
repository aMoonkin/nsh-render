use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nsh_render_core::{
    AcquiredTarget, AlphaMode, ColorSpace, FrameFormat, PhysicalSize, RenderError,
    TargetCompletion, TargetDescription, TargetDmaBufPlane, TargetHandle, TargetLease, Targets,
};

use super::*;
use crate::worker::tests::support::wait_for_at_most;

/// `UDMABUF_CREATE` from linux/udmabuf.h.
const UDMABUF_CREATE: libc::Ioctl = 0x4018_7542 as libc::Ioctl;
/// `UDMABUF_FLAGS_CLOEXEC` from linux/udmabuf.h.
const UDMABUF_FLAGS_CLOEXEC: u32 = 0x01;

#[repr(C)]
struct UdmabufCreate {
    memfd: u32,
    flags: u32,
    offset: u64,
    size: u64,
}

fn page_size() -> usize {
    // SAFETY: a plain query of the process's page size.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 { size as usize } else { 4096 }
}

/// Allocates one LINEAR DMA-BUF of `size` through `/dev/udmabuf`. Returns
/// `None` when the kernel device is unavailable or the ioctl is refused.
fn udmabuf_slot(size: PhysicalSize) -> Option<OwnedFd> {
    let stride = size.width * 4;
    let tight = stride as usize * size.height as usize;
    let page = page_size();
    let len = tight.checked_add(page - 1)? / page * page;
    // SAFETY: a static NUL-terminated path; open returns a new fd or -1.
    let udmabuf = unsafe { libc::open(c"/dev/udmabuf".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if udmabuf < 0 {
        return None;
    }
    // SAFETY: `udmabuf` is a fresh descriptor owned here.
    let udmabuf = unsafe { OwnedFd::from_raw_fd(udmabuf) };
    // SAFETY: static NUL-terminated name and valid memfd flags.
    let memfd = unsafe {
        libc::memfd_create(
            c"nsh-render-host-target-test".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if memfd < 0 {
        return None;
    }
    // SAFETY: `memfd` is a fresh descriptor owned here.
    let memfd = unsafe { OwnedFd::from_raw_fd(memfd) };
    // SAFETY: `memfd` is live; ftruncate sizes the backing file.
    if unsafe { libc::ftruncate(memfd.as_raw_fd(), len as libc::off_t) } != 0 {
        return None;
    }
    // SAFETY: `memfd` is live; sealing shrink pins the size for udmabuf.
    if unsafe { libc::fcntl(memfd.as_raw_fd(), libc::F_ADD_SEALS, libc::F_SEAL_SHRINK) } < 0 {
        return None;
    }
    let create = UdmabufCreate {
        memfd: memfd.as_raw_fd() as u32,
        flags: UDMABUF_FLAGS_CLOEXEC,
        offset: 0,
        size: len as u64,
    };
    // SAFETY: `udmabuf` is open and `create` is a valid UDMABUF_CREATE;
    // success returns a new DMA-BUF descriptor.
    let dmabuf = unsafe { libc::ioctl(udmabuf.as_raw_fd(), UDMABUF_CREATE, &create) };
    if dmabuf < 0 {
        return None;
    }
    // SAFETY: the ioctl returned a new owned descriptor.
    Some(unsafe { OwnedFd::from_raw_fd(dmabuf) })
}

struct MockSlot {
    fd: OwnedFd,
    stride: u32,
    generation: u64,
    borrowed: bool,
}

struct MockState {
    description: TargetDescription,
    slots: Vec<MockSlot>,
}

#[derive(Clone, Copy, Debug)]
struct Submission {
    generation: u64,
    size: PhysicalSize,
    source_generation: u64,
    sync: SubmittedSync,
}

struct MockInner {
    state: Mutex<MockState>,
    blocked: AtomicBool,
    handle_calls: AtomicUsize,
    imports: Mutex<Vec<(u64, usize)>>,
    acquire_calls: AtomicUsize,
    leased: Mutex<std::collections::HashMap<u64, usize>>,
    submissions: Mutex<Vec<Submission>>,
}

struct MockTargets {
    inner: Arc<MockInner>,
}

impl MockTargets {
    fn new(size: PhysicalSize, slot_count: usize) -> Option<Self> {
        let description = TargetDescription::new(
            1,
            size,
            FrameFormat::Rgba8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            1,
            slot_count,
        );
        let slots = Self::build_slots(size, 1, slot_count)?;
        Some(Self {
            inner: Arc::new(MockInner {
                state: Mutex::new(MockState { description, slots }),
                blocked: AtomicBool::new(false),
                handle_calls: AtomicUsize::new(0),
                imports: Mutex::new(Vec::new()),
                acquire_calls: AtomicUsize::new(0),
                leased: Mutex::new(std::collections::HashMap::new()),
                submissions: Mutex::new(Vec::new()),
            }),
        })
    }

    fn build_slots(size: PhysicalSize, generation: u64, count: usize) -> Option<Vec<MockSlot>> {
        let stride = size.width.checked_mul(4)?;
        (0..count)
            .map(|_| {
                Some(MockSlot {
                    fd: udmabuf_slot(size)?,
                    stride,
                    generation,
                    borrowed: false,
                })
            })
            .collect()
    }

    fn resize(&self, size: PhysicalSize) -> bool {
        let mut state = lock(&self.inner.state);
        let generation = state.description.pool_generation + 1;
        let Some(slots) = Self::build_slots(size, generation, state.description.slot_count) else {
            return false;
        };
        state.description = TargetDescription::new(
            generation,
            size,
            state.description.format,
            state.description.color_space,
            state.description.alpha,
            state.description.sample_count,
            state.description.slot_count,
        );
        state.slots = slots;
        true
    }

    fn set_blocked(&self, blocked: bool) {
        self.inner.blocked.store(blocked, Ordering::Release);
    }

    fn submissions(&self) -> Vec<Submission> {
        lock(&self.inner.submissions).clone()
    }

    fn handle_calls(&self) -> usize {
        self.inner.handle_calls.load(Ordering::SeqCst)
    }

    fn imported_slots(&self, generation: u64) -> Vec<usize> {
        lock(&self.inner.imports)
            .iter()
            .filter(|(imported, _)| *imported == generation)
            .map(|(_, slot)| *slot)
            .collect()
    }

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
        let fd = state.slots[slot].fd.try_clone().ok()?;
        state.slots[slot].borrowed = true;
        let generation = state.description.pool_generation;
        let size = state.description.size;
        let stride = state.slots[slot].stride;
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
                stride,
                fd,
            }),
        ))
    }
}

struct MockLease {
    inner: Arc<MockInner>,
    slot: usize,
    generation: u64,
    size: PhysicalSize,
    stride: u32,
    fd: OwnedFd,
}

impl MockLease {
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
        let mut planes = [None; 4];
        planes[0] = Some(TargetDmaBufPlane {
            fd: self.fd.as_fd(),
            offset: 0,
            stride: self.stride,
        });
        TargetHandle::DmaBuf {
            planes,
            plane_count: 1,
            modifier: 0,
        }
    }

    fn submit(self: Box<Self>, completion: TargetCompletion) -> Result<(), RenderError> {
        lock(&self.inner.submissions).push(Submission {
            generation: self.generation,
            size: self.size,
            source_generation: completion.source_generation,
            sync: SubmittedSync::from(&completion.sync),
        });
        self.finish();
        Ok(())
    }

    fn release(self: Box<Self>) {
        self.finish();
    }
}

fn spawn_rig(
    size: PhysicalSize,
    slot_count: usize,
    sample_count: u32,
) -> Option<HostRig<MockTargets>> {
    let targets = Arc::new(MockTargets::new(size, slot_count)?);
    Some(spawn_rig_with_targets(
        targets,
        size,
        test_options(sample_count),
    ))
}

fn open_fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|entries| entries.filter_map(Result::ok).count())
        .unwrap_or(0)
}

/// Waits until at least `count` host frames were submitted, checking the
/// worker's errors first so an adapter that cannot import DMA-BUFs skips the
/// test cleanly instead of timing out.
fn wait_for_host_frames(rig: &HostRig<MockTargets>, count: usize, mut step: impl FnMut()) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        step();
        if rig.targets.submissions().len() >= count {
            return true;
        }
        let errors = rig.errors();
        if errors
            .iter()
            .any(|error| error.code == nsh_render_core::protocol::codes::FEATURE_UNAVAILABLE)
        {
            println!("skipped: the wgpu adapter cannot import the host DMA-BUF target: {errors:?}");
            return false;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {count} submitted host frames; errors: {errors:?}");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn host_owned_dmabuf_targets_render_and_cache_their_imports() {
    let size = PhysicalSize::new(64, 48);
    let Some(rig) = spawn_rig(size, 2, 1) else {
        eprintln!("skipping DMA-BUF host target test: /dev/udmabuf is unavailable");
        return;
    };
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    for _ in 0..4 {
        rig.tick(now);
        now += 1.0 / 120.0;
    }
    if !wait_for_host_frames(&rig, 3, || {}) {
        rig.shutdown();
        return;
    }
    let stats = rig.wait_stats("three displayed host frames", |stats| stats.displayed >= 3);
    assert_eq!(stats.generation, 1);
    assert_eq!(stats.present_mode, PresentMode::DmaBuf);
    assert_eq!(stats.readback_bytes, 0);
    assert_eq!(stats.target, size);
    assert_eq!(
        stats.target_bytes,
        u64::from(size.width) * u64::from(size.height) * 4
    );
    assert_eq!(stats.pool_slots, 2);
    assert!(stats.pool_in_flight <= 2);
    // Stop continuous rendering and let the worker settle before sampling
    // submissions, imports and handle calls, so the two reads cannot race.
    rig.handle.set_continuous(false);
    wait_for("the viewport to settle clean", || {
        !rig.domain.needs_tick() && rig.targets.total_outstanding() == 0
    });
    let submissions = rig.targets.submissions();
    for submission in &submissions {
        assert_eq!(submission.size, size);
        assert_eq!(submission.generation, 1);
        assert_eq!(submission.source_generation, 1);
        assert!(
            matches!(
                submission.sync,
                SubmittedSync::Ready | SubmittedSync::SyncFd
            ),
            "a Linux host target reports a ready or sync-fd completion"
        );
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
    assert!(rig.scene.renders.load(Ordering::SeqCst) >= 3);
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
    assert_eq!(
        rig.targets.total_outstanding(),
        0,
        "shutdown released every host slot"
    );
}

#[test]
fn a_host_dmabuf_pool_resize_reimports_and_does_not_leak_fds() {
    let first = PhysicalSize::new(64, 48);
    let Some(rig) = spawn_rig(first, 2, 1) else {
        eprintln!("skipping DMA-BUF host target resize test: /dev/udmabuf is unavailable");
        return;
    };
    rig.handle.set_continuous(true);
    let now = std::cell::Cell::new(0.0);
    let initial_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        rig.tick(now.get());
        now.set(now.get() + 1.0 / 120.0);
        if rig
            .targets
            .submissions()
            .iter()
            .filter(|submission| submission.size == first)
            .count()
            >= 2
        {
            break;
        }
        let errors = rig.errors();
        if errors
            .iter()
            .any(|error| error.code == nsh_render_core::protocol::codes::FEATURE_UNAVAILABLE)
        {
            println!("skipped: the wgpu adapter cannot import the host DMA-BUF target: {errors:?}");
            rig.shutdown();
            return;
        }
        assert!(
            Instant::now() < initial_deadline,
            "timed out waiting for two frames of the first extent; errors: {errors:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    rig.wait_stats("two displayed frames of the first extent", |stats| {
        stats.target == first && stats.displayed >= 2
    });
    rig.handle.set_continuous(false);
    wait_for("the viewport to settle clean", || {
        !rig.domain.needs_tick() && rig.targets.total_outstanding() == 0
    });
    let imports_before = rig.targets.handle_calls();
    let warm_fds = open_fd_count();

    let mut previous_imports = imports_before;
    let extents = [
        (2_u64, PhysicalSize::new(64, 64)),
        (3_u64, PhysicalSize::new(64, 80)),
        (4_u64, PhysicalSize::new(64, 96)),
    ];
    for (generation, size) in extents {
        assert!(rig.targets.resize(size), "the mock pool resizes");
        rig.handle.resize(size);
        rig.handle.set_continuous(true);
        wait_for("two frames at the new extent", || {
            rig.tick(now.get());
            now.set(now.get() + 1.0 / 120.0);
            rig.targets
                .submissions()
                .iter()
                .filter(|submission| submission.size == size)
                .count()
                >= 2
        });
        rig.handle.set_continuous(false);
        wait_for("the viewport to settle clean", || {
            !rig.domain.needs_tick() && rig.targets.total_outstanding() == 0
        });
        let mut new_imports = rig.targets.imported_slots(generation);
        let new_import_count = new_imports.len();
        new_imports.sort_unstable();
        new_imports.dedup();
        assert!(
            !new_imports.is_empty(),
            "the new extent imported the host's DMA-BUFs"
        );
        assert_eq!(
            new_import_count,
            new_imports.len(),
            "each new generation imports every slot once"
        );
        assert_eq!(
            rig.targets.handle_calls(),
            previous_imports + new_import_count,
            "the new pool generation re-imports the new extent"
        );
        previous_imports = rig.targets.handle_calls();
        let stats = rig.wait_stats("stats at the new extent", |stats| {
            stats.target == size && stats.generation == 1
        });
        assert_eq!(stats.present_mode, PresentMode::DmaBuf);
    }
    assert!(rig.errors().is_empty(), "{:?}", rig.errors());
    rig.shutdown();
    assert_eq!(
        rig.targets.total_outstanding(),
        0,
        "the resized generations leaked a host slot"
    );
    // Drop the worker's domain before checking descriptor closure, and allow
    // generous margin for unrelated tests running in the same process.
    let HostRig { domain, handle, .. } = rig;
    drop(handle);
    drop(domain);
    wait_for_at_most(
        "the dropped imports to close their descriptors",
        Duration::from_secs(5),
        || open_fd_count() <= warm_fds + 64,
    );
}

#[test]
fn an_exhausted_dmabuf_host_pool_defers_the_tick() {
    let size = PhysicalSize::new(64, 48);
    let Some(rig) = spawn_rig(size, 2, 1) else {
        eprintln!("skipping DMA-BUF host target busy test: /dev/udmabuf is unavailable");
        return;
    };
    rig.handle.set_continuous(true);
    let mut now = 0.0;
    rig.tick(now);
    if !wait_for_host_frames(&rig, 1, || {}) {
        rig.shutdown();
        return;
    }
    rig.targets.set_blocked(true);
    let submitted = rig.targets.submissions().len();
    now += 1.1;
    rig.tick(now);
    now += 1.1;
    rig.tick(now);
    let stats = rig.wait_stats("a busy tick", |stats| stats.skipped_busy >= 1);
    assert!(stats.skipped_busy >= 1);
    assert_eq!(rig.targets.submissions().len(), submitted);
    rig.targets.set_blocked(false);
    wait_for("the owed frame after the pool frees a slot", || {
        rig.targets.submissions().len() > submitted
    });
    rig.shutdown();
}
