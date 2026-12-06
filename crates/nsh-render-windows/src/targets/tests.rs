//! D3D11 shared-texture and shared-fence tests for [`WindowsTargetPool`].
//!
//! These run on a real Windows machine: they create the same D3D11 shared
//! resources the composed host creates and exercise the slot lifecycle, the
//! generation rebuild and the submission hand-off. A machine with no D3D11
//! device skips them.

use std::sync::atomic::Ordering;

use nsh_platform_windows::windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
};
use nsh_platform_windows::windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
};

use super::*;

/// A live D3D11 device, hardware first and WARP as the fallback; `None`
/// where the machine exposes neither.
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

/// The window device set an allocation runs on.
fn host() -> Option<HostDevices> {
    HostDevices::of(d3d11_device()?)
}

/// A pool of `slots` Rgba8 slots at `size`, with its liveness flag.
fn pool(
    host: &HostDevices,
    size: PhysicalSize,
    slots: usize,
) -> (WindowsTargetPool, Arc<AtomicBool>) {
    let hint = TargetHint::new(
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
        AlphaMode::Opaque,
        slots,
    );
    let alive = Arc::new(AtomicBool::new(true));
    let redraw: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let pool = WindowsTargetPool::new(
        hint,
        SourceCapabilities::shared_texture(),
        size,
        host,
        alive.clone(),
        redraw,
    )
    .expect("a host target pool");
    (pool, alive)
}

/// A CPU pool of `slots` Rgba8 pixel buffers at `size`, with its liveness
/// flag.
fn cpu_pool(
    host: &HostDevices,
    size: PhysicalSize,
    slots: usize,
) -> (WindowsTargetPool, Arc<AtomicBool>) {
    let hint = TargetHint::new(
        FrameFormat::Rgba8,
        ColorSpace::Srgb,
        AlphaMode::Opaque,
        slots,
    );
    let alive = Arc::new(AtomicBool::new(true));
    let redraw: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
    let pool = WindowsTargetPool::new(
        hint,
        SourceCapabilities::readback(),
        size,
        host,
        alive.clone(),
        redraw,
    )
    .expect("a CPU host target pool");
    (pool, alive)
}

/// Fills an acquired CPU target's pixels with `value` and returns the byte
/// length the handle exposed.
fn write_pattern(target: &mut AcquiredTarget, value: u8) -> usize {
    match target.handle() {
        TargetHandle::CpuPixels { bytes, .. } => {
            bytes.fill(value);
            bytes.len()
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
}

/// The handle a lease reports, asserting it is a shared D3D12 target.
fn handle_of(target: &mut AcquiredTarget) -> (u64, *mut std::ffi::c_void) {
    match target.handle() {
        TargetHandle::SharedD3d12 {
            texture_handle,
            produced_fence,
            consumed_fence,
            next_fence_value,
        } => {
            assert!(!texture_handle.is_null(), "the texture handle is live");
            assert!(
                !produced_fence.is_null(),
                "the produced fence handle is live"
            );
            assert!(
                !consumed_fence.is_null(),
                "the consumed fence handle is live"
            );
            (next_fence_value, texture_handle)
        }
        other => panic!("a Windows target is a shared D3D12 texture, not {other:?}"),
    }
}

#[test]
fn a_pool_grant_is_single_sampled_and_reports_its_shape() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(64, 48);
    let (pool, _alive) = pool(&host, size, 3);
    let description = pool.description();
    assert_eq!(description.size, size);
    assert_eq!(description.format, FrameFormat::Rgba8);
    assert_eq!(description.color_space, ColorSpace::Srgb);
    assert_eq!(description.alpha, AlphaMode::Opaque);
    assert_eq!(description.sample_count, 1);
    assert_eq!(description.slot_count, 3);
    assert_eq!(
        pool.adapter_luid(),
        Some(host.luid),
        "the pool names the adapter both devices share"
    );
}

#[test]
fn acquiring_claims_slots_until_every_one_is_held() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 8);
    let (pool, _alive) = pool(&host, size, 2);
    let mut first = pool.acquire().expect("a first slot");
    let mut second = pool.acquire().expect("a second slot");
    assert_ne!(first.slot_index(), second.slot_index());
    assert_eq!(first.size(), size);
    assert_eq!(first.pool_generation(), 1);
    let (first_value, _) = handle_of(&mut first);
    let (second_value, _) = handle_of(&mut second);
    assert!(
        second_value > first_value,
        "each acquired target gets its own produced value"
    );
    assert!(pool.acquire().is_none(), "every slot is held");

    // Releasing an unsubmitted target frees its slot without consuming it.
    drop(first);
    let reused = pool.acquire().expect("the released slot");
    assert_eq!(reused.pool_generation(), 1);
    drop(reused);
    drop(second);
}

#[test]
fn a_submission_needs_the_fence_value_the_handle_announced() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 8);
    let (pool, _alive) = pool(&host, size, 1);
    let mut target = pool.acquire().expect("a slot");
    let _ = handle_of(&mut target);
    let error = target
        .submit(TargetCompletion::ready(1))
        .expect_err("a ready target has no produced fence");
    assert_eq!(
        error.code,
        nsh_render_core::protocol::codes::INVALID_OPERATION
    );

    // The rejected submission released the slot.
    let mut target = pool.acquire().expect("the released slot");
    let (value, _) = handle_of(&mut target);
    target
        .submit(TargetCompletion::fence(1, value + 1))
        .expect_err("a mismatched fence value is rejected");
    let target = pool.acquire().expect("the released slot again");
    drop(target);
}

#[test]
fn a_pending_submission_is_taken_once_and_frees_the_slot_when_consumed() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 8);
    // The contract's minimum depth is two; one is clamped up to it.
    let (pool, _alive) = pool(&host, size, 2);
    let mut first = pool.acquire().expect("a slot");
    let first_slot = first.slot_index();
    let (value, _) = handle_of(&mut first);
    first
        .submit(TargetCompletion::fence(7, value))
        .expect("a fenced target submits");
    // One slot is pending and one is held: nothing is free.
    let held = pool.acquire().expect("the other slot");
    assert_ne!(held.slot_index(), first_slot);

    let pending = pool.take_pending().expect("the queued submission");
    assert_eq!(pending.slot, first_slot);
    assert_eq!(pending.value, value);
    assert_eq!(pending.source_generation, 7);
    assert!(pool.take_pending().is_none(), "a submission is taken once");
    assert!(
        pool.acquire().is_none(),
        "the pending slot waits for the host and the other is held"
    );

    // What the host does after the copy: enqueue the consumed signal, record
    // the value and then wait for the GPU to pass it.
    let GenerationBacking::Shared(shared) = &pending.pool else {
        panic!("a GPU pool queues a shared backing");
    };
    shared
        .signal_consumed(&host.ctx4, pending.value)
        .expect("a consumed signal");
    // SAFETY: a plain submission of the queued signal.
    unsafe { host.imm.Flush() };
    shared.mark_consumed(pending.slot, pending.value);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !shared.consumed_reached(pending.value) {
        assert!(
            std::time::Instant::now() < deadline,
            "the GPU must pass the consumed signal"
        );
        std::thread::yield_now();
    }
    let reused = pool
        .acquire()
        .expect("the consumed slot is renderable again");
    assert_eq!(reused.slot_index(), first_slot);
    drop(reused);
    drop(held);
}

#[test]
fn a_newer_submission_supersedes_the_unpainted_one() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 8);
    let (pool, _alive) = pool(&host, size, 2);
    let mut first = pool.acquire().expect("a first slot");
    let (first_value, _) = handle_of(&mut first);
    first
        .submit(TargetCompletion::fence(1, first_value))
        .expect("the first frame");

    let mut second = pool.acquire().expect("a second slot");
    let (second_value, _) = handle_of(&mut second);
    second
        .submit(TargetCompletion::fence(1, second_value))
        .expect("the second frame");

    let pending = pool.take_pending().expect("the newest submission");
    assert_eq!(pending.value, second_value);
    assert!(
        pool.acquire().is_some(),
        "the superseded slot returned without a paint"
    );
}

#[test]
fn a_rebuild_bumps_the_generation_and_changes_the_extent() {
    let Some(host) = host() else {
        return;
    };
    let first = PhysicalSize::new(8, 8);
    let (pool, _alive) = pool(&host, first, 2);
    assert_eq!(pool.description().pool_generation, 1);

    // The same extent and device are a no-op.
    pool.resize_or_rebuild(&host, first);
    assert_eq!(pool.description().pool_generation, 1);

    let second = PhysicalSize::new(16, 12);
    pool.resize_or_rebuild(&host, second);
    let description = pool.description();
    assert_eq!(description.pool_generation, 2);
    assert_eq!(description.size, second);
    let target = pool.acquire().expect("a slot of the new generation");
    assert_eq!(target.pool_generation(), 2);
    assert_eq!(target.size(), second);
}

#[test]
fn repeated_empty_resizes_keep_the_pool_generation() {
    let Some(host) = host() else {
        return;
    };
    let (pool, _alive) = pool(&host, PhysicalSize::new(8, 8), 2);
    assert_eq!(pool.description().pool_generation, 1);

    // The first transition to an empty extent drops the generation once.
    let empty = PhysicalSize::new(0, 0);
    pool.resize_or_rebuild(&host, empty);
    assert_eq!(pool.description().pool_generation, 2);
    assert_eq!(pool.description().size, empty);
    assert!(
        pool.acquire().is_none(),
        "an empty extent hands out no slot"
    );

    // A minimized window keeps reporting 0x0: every further resize must be
    // a no-op, not another rebuild.
    for _ in 0..4 {
        pool.resize_or_rebuild(&host, empty);
    }
    assert_eq!(
        pool.description().pool_generation,
        2,
        "repeated empty resizes must not bump the generation"
    );
}

#[test]
fn a_readback_source_is_offered_cpu_pixels() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 4);
    let (pool, _alive) = cpu_pool(&host, size, 3);
    let description = pool.description();
    assert_eq!(description.size, size);
    assert_eq!(description.format, FrameFormat::Rgba8);
    assert_eq!(description.color_space, ColorSpace::Srgb);
    assert_eq!(description.sample_count, 1);
    assert_eq!(
        pool.adapter_luid(),
        Some(host.luid),
        "a CPU pool still names the adapter its frames upload to"
    );
    let mut target = pool.acquire().expect("a CPU slot");
    match target.handle() {
        TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } => {
            assert_eq!(padded_bytes_per_row, 8 * 4);
            assert_eq!(bytes.len(), 8 * 4 * 4);
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
}

#[test]
fn cpu_pool_grants_rgba8_and_reuses_preallocated_buffers() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 4);
    let (pool, _alive) = cpu_pool(&host, size, 2);
    let bytes_per_slot = 8 * 4 * 4;

    let mut target = pool.acquire().expect("a CPU slot");
    let slot = target.slot_index();
    let address;
    {
        let (bytes, row) = match target.handle() {
            TargetHandle::CpuPixels {
                bytes,
                padded_bytes_per_row,
            } => (bytes, padded_bytes_per_row),
            other => panic!("a CPU target hands out pixels, not {other:?}"),
        };
        assert_eq!(row, 8 * 4, "rows are tightly packed");
        assert_eq!(bytes.len(), bytes_per_slot);
        address = bytes.as_ptr();
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = (index % 251) as u8;
        }
    }
    target
        .submit(TargetCompletion::ready(1))
        .expect("a ready CPU target submits");

    let pending = pool.take_pending().expect("the queued CPU frame");
    assert_eq!(pending.slot, slot);
    assert_eq!(pending.source_generation, 1);
    let GenerationBacking::Cpu(cpu) = &pending.pool else {
        panic!("a CPU pool queues a CPU backing");
    };
    assert!(
        cpu.with_slot_pixels(slot, |pixels, row| {
            assert_eq!(row, 8 * 4);
            assert_eq!(pixels.len(), bytes_per_slot);
            for (index, byte) in pixels.iter().enumerate() {
                assert_eq!(
                    *byte,
                    (index % 251) as u8,
                    "pixel {index} survives the hand-off"
                );
            }
        }),
        "the submitted buffer is still in its slot"
    );

    // The upload freed the slot; the same pre-allocated buffer comes back.
    let mut reused = pool.acquire().expect("the consumed slot is free");
    assert_eq!(reused.slot_index(), slot);
    match reused.handle() {
        TargetHandle::CpuPixels { bytes, .. } => {
            assert_eq!(bytes.len(), bytes_per_slot);
            assert_eq!(
                bytes.as_ptr(),
                address,
                "the pre-allocated buffer is reused, not re-allocated"
            );
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
}

#[test]
fn cpu_pool_rejects_fence_sync_and_returns_slot() {
    let Some(host) = host() else {
        return;
    };
    let (pool, _alive) = cpu_pool(&host, PhysicalSize::new(8, 4), 2);
    let target = pool.acquire().expect("a CPU slot");
    let error = target
        .submit(TargetCompletion::fence(1, 9))
        .expect_err("a CPU frame cannot be signalled through a fence");
    assert_eq!(
        error.code,
        nsh_render_core::protocol::codes::INVALID_OPERATION
    );

    // The rejected submission restored the buffer and freed the slot.
    let mut again = pool.acquire().expect("the released slot");
    match again.handle() {
        TargetHandle::CpuPixels { bytes, .. } => assert_eq!(bytes.len(), 8 * 4 * 4),
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
}

#[test]
fn cpu_pool_drop_without_submit_restores_buffer_and_frees_slot() {
    let Some(host) = host() else {
        return;
    };
    let size = PhysicalSize::new(8, 4);
    let (pool, _alive) = cpu_pool(&host, size, 2);
    let first = pool.acquire().expect("a first slot");
    let second = pool.acquire().expect("a second slot");
    assert!(pool.acquire().is_none(), "every slot is held");

    let first_slot = first.slot_index();
    drop(first);
    let mut reused = pool.acquire().expect("the dropped slot returns");
    assert_eq!(reused.slot_index(), first_slot);
    match reused.handle() {
        TargetHandle::CpuPixels { bytes, .. } => {
            assert_eq!(bytes.len(), 8 * 4 * 4, "the buffer came back intact")
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
    drop(reused);
    drop(second);
}

#[test]
fn cpu_pool_superseded_submission_releases_previous_slot() {
    let Some(host) = host() else {
        return;
    };
    let (pool, _alive) = cpu_pool(&host, PhysicalSize::new(8, 4), 2);
    let mut first = pool.acquire().expect("a first slot");
    let first_slot = first.slot_index();
    assert_eq!(write_pattern(&mut first, 0x11), 8 * 4 * 4);
    first
        .submit(TargetCompletion::ready(1))
        .expect("the first frame");

    let mut second = pool.acquire().expect("a second slot");
    let second_slot = second.slot_index();
    assert_ne!(second_slot, first_slot);
    assert_eq!(write_pattern(&mut second, 0x22), 8 * 4 * 4);
    second
        .submit(TargetCompletion::ready(1))
        .expect("the second frame");

    // The newest frame wins; the first slot returned without a paint.
    let pending = pool.take_pending().expect("the newest submission");
    assert_eq!(pending.slot, second_slot);
    let reused = pool.acquire().expect("the superseded slot returned");
    assert_eq!(reused.slot_index(), first_slot);

    let GenerationBacking::Cpu(cpu) = &pending.pool else {
        panic!("a CPU pool queues a CPU backing");
    };
    assert!(
        cpu.with_slot_pixels(second_slot, |pixels, _| {
            assert!(
                pixels.iter().all(|byte| *byte == 0x22),
                "the pending frame carries the second slot's pixels"
            );
        }),
        "the pending slot still holds its buffer"
    );
    drop(reused);
}

#[test]
fn cpu_pool_resize_bumps_generation_and_updates_buffer_extent() {
    let Some(host) = host() else {
        return;
    };
    let first = PhysicalSize::new(8, 4);
    let (pool, _alive) = cpu_pool(&host, first, 2);
    assert_eq!(pool.description().pool_generation, 1);

    let mut target = pool.acquire().expect("a slot of the first generation");
    match target.handle() {
        TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } => {
            assert_eq!(padded_bytes_per_row, 8 * 4);
            assert_eq!(bytes.len(), 8 * 4 * 4);
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
    drop(target);

    let second = PhysicalSize::new(16, 12);
    pool.resize_or_rebuild(&host, second);
    let description = pool.description();
    assert_eq!(description.pool_generation, 2);
    assert_eq!(description.size, second);
    let mut target = pool.acquire().expect("a slot of the second generation");
    assert_eq!(target.pool_generation(), 2);
    match target.handle() {
        TargetHandle::CpuPixels {
            bytes,
            padded_bytes_per_row,
        } => {
            assert_eq!(padded_bytes_per_row, 16 * 4);
            assert_eq!(bytes.len(), 16 * 12 * 4);
        }
        other => panic!("a CPU target hands out pixels, not {other:?}"),
    }
    drop(target);

    // An empty extent suspends acquisition; repeated empty resizes are a
    // no-op rather than another generation bump.
    let empty = PhysicalSize::new(0, 0);
    pool.resize_or_rebuild(&host, empty);
    assert_eq!(pool.description().pool_generation, 3);
    assert!(
        pool.acquire().is_none(),
        "an empty extent hands out no slot"
    );
    for _ in 0..4 {
        pool.resize_or_rebuild(&host, empty);
    }
    assert_eq!(
        pool.description().pool_generation,
        3,
        "repeated empty resizes must not bump the generation"
    );
}

#[test]
fn shutdown_hands_out_nothing() {
    let Some(host) = host() else {
        return;
    };
    let (pool, _alive) = pool(&host, PhysicalSize::new(8, 8), 2);
    assert!(pool.acquire().is_some());
    pool.shutdown();
    assert!(
        pool.acquire().is_none(),
        "a torn-down pool hands out nothing"
    );
    assert!(!pool.inner.alive.load(Ordering::Acquire));
}
