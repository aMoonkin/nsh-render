use std::sync::{Arc, Mutex};

use nsh_render_core::{FrameDelivery, FrameSink};
use objc2_io_surface::{IOSurfaceLockOptions, IOSurfaceRef};

use crate::iosurface::{BGRA, RGHA};

use super::*;

/// A sink that holds deliveries so a test decides when the mailbox
/// presents them, supersedes them or tears them down.
struct Harness {
    pool: AppleTargetPool,
    alive: Arc<AtomicBool>,
    deliveries: Arc<Mutex<Vec<FrameDelivery>>>,
}

impl Harness {
    /// A GPU (zero-copy) pool at `size` with the given depth and format.
    fn gpu(slot_count: usize, format: FrameFormat, color_space: ColorSpace) -> Self {
        let hint = TargetHint::new(format, color_space, AlphaMode::Opaque, slot_count);
        let capabilities = SourceCapabilities::iosurface()
            .with_format(format)
            .with_color_space(color_space);
        Self::new(hint, capabilities, PhysicalSize::new(8, 4))
    }

    /// A pool with exactly `slots` slots in the given mode.
    fn new(hint: TargetHint, capabilities: SourceCapabilities, size: PhysicalSize) -> Self {
        let deliveries = Arc::new(Mutex::new(Vec::new()));
        let sink: FrameSink = {
            let deliveries = Arc::clone(&deliveries);
            Arc::new(move |delivery| {
                deliveries
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .push(delivery)
            })
        };
        let alive = Arc::new(AtomicBool::new(true));
        let pool = AppleTargetPool::new(
            hint,
            capabilities,
            size,
            FrameOutlet::new(sink),
            Arc::clone(&alive),
        );
        Self {
            pool,
            alive,
            deliveries,
        }
    }

    /// Takes the one queued delivery.
    fn take(&self) -> FrameDelivery {
        let mut deliveries = self
            .deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(deliveries.len(), 1, "exactly one delivery is queued");
        deliveries.pop().expect("a queued delivery")
    }

    /// Settles the queued delivery the way the main queue would:
    /// `confirm` runs the present hook, and the drop always runs the
    /// release hook.
    fn settle(&self, confirm: bool) {
        let mut delivery = self.take();
        if confirm {
            delivery.confirm_presented();
        }
        drop(delivery);
    }
}

fn submit(target: AcquiredTarget) {
    target
        .submit(TargetCompletion::ready(0))
        .expect("a ready target submits");
}

#[test]
fn every_slot_can_be_acquired_and_dropping_one_frees_it() {
    let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let description = harness.pool.description();
    assert_eq!(description.slot_count, TARGET_SLOTS);

    let mut targets = Vec::new();
    for _ in 0..description.slot_count {
        targets.push(harness.pool.acquire().expect("every slot is free at first"));
    }
    let mut indices: Vec<usize> = targets.iter().map(AcquiredTarget::slot_index).collect();
    indices.sort_unstable();
    indices.dedup();
    assert_eq!(indices.len(), description.slot_count, "distinct slots");
    assert!(
        harness.pool.acquire().is_none(),
        "an exhausted pool hands out nothing"
    );

    // A source that abandons a frame returns its slot at once, without
    // waiting for the main queue.
    drop(targets.pop());
    assert!(
        harness.pool.acquire().is_some(),
        "an abandoned target is immediately reusable"
    );
}

#[test]
fn confirming_a_frame_commits_its_slot_and_retires_the_previous_one() {
    let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let first = harness.pool.acquire().expect("the first slot");
    let first_slot = first.slot_index();
    // Free the second slot so the only one in flight is `first`.
    let second = harness.pool.acquire().expect("the second slot");
    let second_slot = second.slot_index();
    assert_ne!(first_slot, second_slot);
    drop(second);

    submit(first);
    harness.settle(true);

    // The committed slot is protected; the other is the one acquired.
    let next = harness.pool.acquire().expect("the free slot");
    assert_eq!(next.slot_index(), second_slot);
    assert_ne!(next.slot_index(), first_slot);
    assert!(
        harness.pool.acquire().is_none(),
        "the on-screen slot is not re-acquired while the other is held"
    );

    // Committing the second slot retires the first, which becomes free.
    submit(next);
    harness.settle(true);
    let reused = harness.pool.acquire().expect("the retired slot");
    assert_eq!(reused.slot_index(), first_slot);
}

#[test]
fn a_superseded_submission_frees_its_slot_without_touching_the_screen() {
    let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let shown = harness.pool.acquire().expect("the first slot");
    let shown_slot = shown.slot_index();
    submit(shown);
    harness.settle(true);

    let superseded = harness.pool.acquire().expect("the other slot");
    let superseded_slot = superseded.slot_index();
    assert_ne!(shown_slot, superseded_slot);
    submit(superseded);
    // The mailbox coalesced the delivery: the release hook runs, the
    // present hook does not.
    harness.settle(false);

    let again = harness.pool.acquire().expect("the superseded slot returns");
    assert_eq!(again.slot_index(), superseded_slot);
    assert_ne!(
        again.slot_index(),
        shown_slot,
        "a superseded frame never becomes the on-screen slot"
    );
}

#[test]
fn a_resize_rebuilds_the_pool_and_old_targets_stay_safe() {
    let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let before = harness.pool.description();
    let dropped = harness.pool.acquire().expect("an old-generation slot");
    let submitted = harness.pool.acquire().expect("another old-generation slot");

    let new_size = PhysicalSize::new(16, 12);
    harness.pool.resize(new_size);
    let after = harness.pool.description();
    assert_eq!(after.pool_generation, before.pool_generation + 1);
    assert_eq!(after.size, new_size);

    let fresh = harness.pool.acquire().expect("a new-generation slot");
    assert_eq!(fresh.pool_generation(), after.pool_generation);
    assert_eq!(fresh.size(), new_size);

    // An abandoned old target releases into its own generation.
    drop(dropped);
    // A submitted old target presents normally and commits in its own
    // generation; it must not disturb the new generation's slots.
    submit(submitted);
    let mut delivery = harness.take();
    assert_eq!(
        delivery.frame.size(),
        before.size,
        "the old generation presents at its own extent"
    );
    delivery.confirm_presented();
    drop(delivery);

    let another = harness
        .pool
        .acquire()
        .expect("the new generation is intact");
    assert_eq!(another.pool_generation(), after.pool_generation);
    assert_ne!(another.slot_index(), fresh.slot_index());
    drop(another);
    drop(fresh);
    // Both new-generation slots are free again.
    let first_free = harness.pool.acquire().expect("a free new slot");
    let second_free = harness.pool.acquire().expect("the other free new slot");
    assert_ne!(first_free.slot_index(), second_free.slot_index());
    assert!(harness.pool.acquire().is_none());
}

#[test]
fn an_empty_resize_suspends_acquisition_until_a_real_one() {
    let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let before = harness.pool.description();

    harness.pool.resize(PhysicalSize::new(0, 0));
    let empty = harness.pool.description();
    assert_eq!(empty.pool_generation, before.pool_generation + 1);
    assert!(empty.size.is_empty());
    assert!(harness.pool.acquire().is_none());

    harness.pool.resize(PhysicalSize::new(6, 5));
    let restored = harness.pool.description();
    assert_eq!(restored.pool_generation, empty.pool_generation + 1);
    assert_eq!(restored.size, PhysicalSize::new(6, 5));
    let target = harness
        .pool
        .acquire()
        .expect("a real size restores the pool");
    assert_eq!(target.size(), PhysicalSize::new(6, 5));
}

#[test]
fn cpu_mode_maps_the_surface_in_the_granted_format() {
    let size = PhysicalSize::new(4, 3);
    let hint = TargetHint::new(
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
        AlphaMode::Opaque,
        TARGET_SLOTS,
    );
    let harness = Harness::new(hint, SourceCapabilities::readback(), size);
    let description = harness.pool.description();
    // Core Animation composites BGRA natively, so the SDR grant is BGRA8
    // even though the CPU source hinted RGBA8.
    assert_eq!(description.format, FrameFormat::Bgra8);

    let mut target = harness.pool.acquire().expect("a CPU target");
    let (stride, height, width) = {
        let TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } = target.handle()
        else {
            panic!("a readback source is handed CPU pixels");
        };
        assert!(
            padded_bytes_per_row as usize >= width_bytes(description.size.width),
            "the stride covers a packed row"
        );
        let height = description.size.height as usize;
        let width = description.size.width as usize;
        let stride = padded_bytes_per_row as usize;
        bytes[0..4].copy_from_slice(&[10, 20, 30, 255]);
        let last = (height - 1) * stride + (width - 1) * 4;
        bytes[last..last + 4].copy_from_slice(&[40, 50, 60, 255]);
        (stride, height, width)
    };
    submit(target);

    let delivery = harness.take();
    let Frame::Surface(surface) = &delivery.frame else {
        panic!("a target presents as an IOSurface");
    };
    assert!(
        surface.is_uploaded(),
        "a CPU target reports as the framework's upload, matching Linux and Windows"
    );
    // SAFETY: the delivery holds the surface for this call.
    let raw = unsafe { surface.as_ptr().cast::<IOSurfaceRef>().as_ref() };
    assert_eq!(
        raw.pixel_format(),
        BGRA as u32,
        "the surface tag matches the granted BGRA8 format"
    );
    assert_eq!(raw.bytes_per_element(), 4);
    assert_eq!(raw.bytes_per_row(), stride);
    assert!(raw.alloc_size() >= stride * height);

    let options = IOSurfaceLockOptions::ReadOnly;
    let mut seed = 0_u32;
    // SAFETY: a live surface the delivery keeps alive, locked read-only.
    assert_eq!(unsafe { raw.lock(options, &mut seed) }, 0);
    let base = raw.base_address().as_ptr().cast::<u8>();
    let row = raw.bytes_per_row();
    // SAFETY: the rows below lie inside the allocation.
    let first = unsafe { std::slice::from_raw_parts(base, 4) };
    assert_eq!(
        first,
        [10, 20, 30, 255],
        "the source's bytes reach the surface in the granted order"
    );
    let last =
        unsafe { std::slice::from_raw_parts(base.add((height - 1) * row + (width - 1) * 4), 4) };
    assert_eq!(last, [40, 50, 60, 255]);
    // SAFETY: matching unlock of the lock taken above.
    assert_eq!(unsafe { raw.unlock(options, &mut seed) }, 0);
    drop(delivery);
}

#[test]
fn an_hdr_pool_allocates_half_float_surfaces() {
    let hint = TargetHint::new(
        FrameFormat::Rgba16Float,
        ColorSpace::Hdr,
        AlphaMode::Opaque,
        TARGET_SLOTS,
    );
    let capabilities = SourceCapabilities::iosurface()
        .with_format(FrameFormat::Rgba16Float)
        .with_color_space(ColorSpace::Hdr);
    let harness = Harness::new(hint, capabilities, PhysicalSize::new(4, 2));
    let description = harness.pool.description();
    assert_eq!(description.format, FrameFormat::Rgba16Float);
    assert_eq!(description.color_space, ColorSpace::Hdr);
    assert_eq!(description.bytes_per_target(), 4 * 2 * 8);

    let mut target = harness.pool.acquire().expect("an HDR target");
    let TargetHandle::IoSurface(ptr) = target.handle() else {
        panic!("a zero-copy source is handed an IOSurface");
    };
    // SAFETY: the lease keeps the surface alive for this borrow.
    let raw = unsafe { ptr.cast::<IOSurfaceRef>().as_ref() };
    assert_eq!(raw.bytes_per_element(), 8);
    assert_eq!(raw.pixel_format(), RGHA as u32);
    assert!(raw.bytes_per_row() >= 4 * 8);
    assert!(raw.alloc_size() >= 4 * 2 * 8);
}

#[test]
fn an_hdr_color_space_upgrades_an_eight_bit_hint() {
    // An HDR color space is enough to grant the half-float surface, even if
    // the source's format hint still says eight-bit.
    let hint = TargetHint::new(
        FrameFormat::Bgra8,
        ColorSpace::Hdr,
        AlphaMode::Opaque,
        TARGET_SLOTS,
    );
    let capabilities = SourceCapabilities::iosurface()
        .with_format(FrameFormat::Bgra8)
        .with_color_space(ColorSpace::Hdr);
    let harness = Harness::new(hint, capabilities, PhysicalSize::new(4, 2));
    let description = harness.pool.description();
    assert_eq!(description.format, FrameFormat::Rgba16Float);
    assert_eq!(description.color_space, ColorSpace::Hdr);

    let mut target = harness.pool.acquire().expect("an HDR target");
    let TargetHandle::IoSurface(ptr) = target.handle() else {
        panic!("a zero-copy source is handed an IOSurface");
    };
    // SAFETY: the lease keeps the surface alive for this borrow.
    let raw = unsafe { ptr.cast::<IOSurfaceRef>().as_ref() };
    assert_eq!(raw.pixel_format(), RGHA as u32);
}

#[test]
fn shutdown_stops_handing_out_and_presenting_slots() {
    let harness = Harness::gpu(TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let target = harness.pool.acquire().expect("a target before shutdown");
    harness.pool.shutdown();
    assert!(!harness.alive.load(Ordering::Acquire));
    assert!(harness.pool.acquire().is_none());

    // A target acquired before teardown submits cleanly, releasing its
    // slot without queuing a delivery for a dead host.
    target
        .submit(TargetCompletion::ready(0))
        .expect("a dead host accepts and releases a target");
    assert!(
        harness
            .deliveries
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_empty(),
        "a torn-down host queues no frame"
    );
}

/// The bytes a packed row of `width` four-byte texels occupies.
fn width_bytes(width: u32) -> usize {
    width as usize * 4
}

#[test]
fn slot_count_is_clamped_to_the_contract_range() {
    let capabilities = SourceCapabilities::iosurface();
    let cases = [
        (0, TARGET_SLOTS),
        (1, MIN_TARGET_SLOTS),
        (MAX_TARGET_SLOTS + 1, MAX_TARGET_SLOTS),
    ];
    for (requested, expected) in cases {
        let hint = TargetHint::new(
            FrameFormat::Bgra8,
            ColorSpace::Srgb,
            AlphaMode::Opaque,
            requested,
        );
        let harness = Harness::new(hint, capabilities, PhysicalSize::new(4, 2));
        assert_eq!(
            harness.pool.description().slot_count,
            expected,
            "requested slot count {requested} clamps to {expected}"
        );
    }
}

#[test]
fn a_zero_sized_pool_starts_empty_and_allocates_later() {
    let hint = TargetHint::new(
        FrameFormat::Bgra8,
        ColorSpace::Srgb,
        AlphaMode::Opaque,
        TARGET_SLOTS,
    );
    let harness = Harness::new(
        hint,
        SourceCapabilities::iosurface(),
        PhysicalSize::new(0, 0),
    );
    let description = harness.pool.description();
    assert!(description.size.is_empty());
    assert!(harness.pool.acquire().is_none());

    harness.pool.resize(PhysicalSize::new(4, 2));
    let target = harness
        .pool
        .acquire()
        .expect("a real extent allocates slots");
    assert_eq!(target.size(), PhysicalSize::new(4, 2));
}

#[test]
fn a_same_size_resize_is_a_no_op_and_shutdown_keeps_the_pool_empty() {
    let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let before = harness.pool.description();
    harness.pool.resize(before.size);
    let after = harness.pool.description();
    assert_eq!(
        after.pool_generation, before.pool_generation,
        "a same-size resize preserves the pool generation"
    );

    harness.pool.shutdown();
    let shut_down = harness.pool.description();
    harness.pool.resize(PhysicalSize::new(16, 12));
    let resized = harness.pool.description();
    assert_eq!(
        resized.pool_generation, shut_down.pool_generation,
        "a resize after shutdown allocates nothing"
    );
    assert_eq!(resized.size, shut_down.size);
    assert!(harness.pool.acquire().is_none());
}

#[test]
fn an_in_use_iosurface_is_not_reacquired() {
    let harness = Harness::gpu(MIN_TARGET_SLOTS, FrameFormat::Bgra8, ColorSpace::Srgb);
    let first = harness.pool.acquire().expect("the first slot");
    let first_slot = first.slot_index();
    let second = harness.pool.acquire().expect("the second slot");
    let second_slot = second.slot_index();
    assert_ne!(first_slot, second_slot);
    drop(second);

    let mut first = first;
    let TargetHandle::IoSurface(ptr) = first.handle() else {
        panic!("a zero-copy source is handed an IOSurface");
    };
    // SAFETY: the lease keeps the generation's surface alive.
    let raw = unsafe { ptr.cast::<IOSurfaceRef>().as_ref() };
    raw.increment_use_count();
    drop(first);

    // The marked slot is still in use, so only the other free slot is
    // handed out; once both are unavailable the pool yields nothing.
    let other = harness.pool.acquire().expect("the other free slot");
    assert_eq!(other.slot_index(), second_slot);
    assert_ne!(other.slot_index(), first_slot);
    assert!(harness.pool.acquire().is_none());
    drop(other);

    raw.decrement_use_count();
    let reused = harness.pool.acquire().expect("the freed slot returns");
    assert_eq!(reused.slot_index(), first_slot);
}
