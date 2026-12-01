//! The presenter worker tests.

use nsh_render_core::{PresentMode, RenderStats};

use crate::present::{PoolPlan, PresenterFacts, TargetBacking, TargetPool};
use crate::worker::generation::stats_snapshot;
use crate::worker::pacing::Timings;
use crate::*;

#[test]
fn metal_targets_use_iosurfaces_without_readback_buffers() {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    let events: EventSink = Arc::new(|_| {});
    let cx = domain.acquire(0, events).expect("Metal test device");
    assert_eq!(cx.target_format(), wgpu::TextureFormat::Bgra8Unorm);
    let pool = TargetPool::build(
        &cx.device,
        PhysicalSize::new(64, 32),
        &cx.capabilities(),
        false,
        TARGET_SLOTS,
    )
    .expect("an IOSurface pool");
    assert_eq!(pool.slots.len(), TARGET_SLOTS);
    assert_eq!(pool.plan(), PoolPlan::IoSurface);
    assert!(pool.slots.iter().all(|slot| {
        matches!(slot.backing, TargetBacking::IoSurface { .. }) && !slot.in_flight
    }));
    assert!(pool.facts().zero_copy);
}

#[test]
fn present_mode_maps_both_backings() {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    let events: EventSink = Arc::new(|_| {});
    let cx = domain.acquire(0, events).expect("Metal test device");
    // The readback backing: a staging buffer and its padded row.
    let buffer = cx.device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("test readback"),
        size: 256 * 64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let readback = TargetBacking::Readback {
        buffer,
        padded_bytes_per_row: 256,
    };
    assert_eq!(readback.present_mode(), PresentMode::Readback);
    assert_eq!(readback.readback_bytes(64), 256 * 64);
    assert!(!readback.zero_copy());
    let pool = TargetPool::build(
        &cx.device,
        PhysicalSize::new(64, 64),
        &cx.capabilities(),
        false,
        TARGET_SLOTS,
    )
    .expect("an IOSurface pool");
    let facts = pool.facts();
    assert_eq!(facts.present_mode, PresentMode::IoSurface);
    assert_eq!(facts.readback_bytes, 0);
    assert!(facts.zero_copy);
}

#[cfg(any(feature = "readback-frames", test))]
#[test]
fn readback_facts_report_the_copied_bytes() {
    // The readback presenter cannot be forced on the test device (its
    // IOSurface allocation does not fail), so the facts of a pool built
    // for a format the surface path cannot present stand in for the live
    // fallback: a frame on that path copies the whole padded target,
    // never zero bytes.
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    let events: EventSink = Arc::new(|_| {});
    let cx = domain.acquire(0, events).expect("Metal test device");
    let mut capabilities = cx.capabilities();
    capabilities.format = wgpu::TextureFormat::Rgba8Unorm;
    let size = PhysicalSize::new(64, 64);
    let pool = TargetPool::build(&cx.device, size, &capabilities, false, TARGET_SLOTS)
        .expect("a readback pool");
    let facts = pool.facts();
    assert_eq!(pool.plan(), PoolPlan::Readback);
    assert_eq!(facts.present_mode, PresentMode::Readback);
    assert_eq!(facts.target, size);
    assert_eq!(facts.target_bytes, 64 * 64 * 4);
    assert_eq!(facts.pool_slots, TARGET_SLOTS as u32);
    assert_eq!(facts.pool_in_flight, 0);
    // 64 texels × 4 bytes is already row-aligned: no padding.
    assert_eq!(facts.readback_bytes, 64 * 64 * 4);
    assert!(!facts.zero_copy);
}

#[test]
fn stats_snapshot_combines_counters_timings_and_facts() {
    let base = RenderStats {
        submitted: 7,
        ..RenderStats::default()
    };
    let timings = Timings {
        update: (1.0, 2.0),
        encode: (3.0, 4.0),
        present: (5.0, 6.0),
        cycle: (7.0, 8.0),
    };
    let facts = PresenterFacts {
        present_mode: PresentMode::Readback,
        zero_copy: false,
        target: PhysicalSize::new(32, 16),
        target_bytes: 32 * 16 * 4,
        pool_slots: 3,
        pool_in_flight: 1,
        readback_bytes: 32 * 16 * 4,
    };
    let stats = stats_snapshot(base, timings, Some((2, facts)));
    assert_eq!(stats.submitted, 7);
    assert_eq!((stats.update_ms, stats.update_ms_max), (1.0, 2.0));
    assert_eq!((stats.encode_ms, stats.encode_ms_max), (3.0, 4.0));
    assert_eq!((stats.present_ms, stats.present_ms_max), (5.0, 6.0));
    assert_eq!((stats.slot_cycle_ms, stats.slot_cycle_ms_max), (7.0, 8.0));
    assert_eq!(stats.present_mode, PresentMode::Readback);
    assert_eq!(stats.generation, 2);
    assert_eq!(stats.target, PhysicalSize::new(32, 16));
    assert_eq!(stats.target_bytes, 32 * 16 * 4);
    assert_eq!(stats.pool_slots, 3);
    assert_eq!(stats.pool_in_flight, 1);
    assert_eq!(stats.readback_bytes, 32 * 16 * 4);
    // Without a generation the counters and timings still apply.
    let stats = stats_snapshot(base, timings, None);
    assert_eq!(stats.generation, 0);
    assert_eq!(stats.update_ms, 1.0);
}
