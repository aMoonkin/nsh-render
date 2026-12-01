//! The characterization worker tests.

use nsh_render_core::PresentMode;
use objc2_io_surface::IOSurfaceRef;

use crate::present::{PoolPlan, TargetBacking, TargetPool};
use crate::*;

fn test_context() -> WgpuContext {
    let domain = WgpuDeviceDomain::new(WgpuOptions::default());
    let events: EventSink = Arc::new(|_| {});
    domain.acquire(0, events).expect("Metal test device")
}

#[test]
fn an_apple_surface_is_not_reused_while_it_is_on_screen_or_in_use() {
    let cx = test_context();
    let pool = TargetPool::build(
        &cx.device,
        PhysicalSize::new(64, 64),
        &cx.capabilities(),
        false,
        TARGET_SLOTS,
    )
    .expect("an IOSurface pool");
    assert_eq!(pool.plan(), PoolPlan::IoSurface);
    let addresses: Vec<*const IOSurfaceRef> = pool
        .slots
        .iter()
        .map(|slot| match &slot.backing {
            TargetBacking::IoSurface { surface } => &**surface as *const IOSurfaceRef,
            _ => panic!("the Metal test device presents through IOSurfaces"),
        })
        .collect();
    for (window, pair) in addresses.windows(2).enumerate() {
        assert_ne!(pair[0], pair[1], "slot {} is a surface of its own", window);
    }
    for index in 0..pool.slots.len() {
        assert!(pool.slot_available(index, None));
        assert!(
            !pool.slot_available(index, Some(index)),
            "the slot on screen is never rendered into"
        );
        let other = (index + 1) % pool.slots.len();
        assert!(
            pool.slot_available(index, Some(other)),
            "another slot on screen does not hold this one"
        );
    }
}

#[cfg(any(feature = "readback-frames", test))]
#[test]
fn a_readback_slot_is_free_again_as_soon_as_its_frame_was_collected() {
    let cx = test_context();
    let mut capabilities = cx.capabilities();
    capabilities.format = wgpu::TextureFormat::Rgba8Unorm;
    let pool = TargetPool::build(
        &cx.device,
        PhysicalSize::new(64, 64),
        &capabilities,
        false,
        TARGET_SLOTS,
    )
    .expect("a readback pool");
    assert_eq!(pool.plan(), PoolPlan::Readback);
    for index in 0..pool.slots.len() {
        // The CPU has the frame once the completion was collected, so
        // being the slot handed to the presenter does not hold it.
        assert!(pool.slot_available(index, Some(index)));
    }
}

#[test]
fn the_presenter_falls_back_from_iosurfaces_to_cpu_readback() {
    let cx = test_context();
    let capabilities = cx.capabilities();
    let size = PhysicalSize::new(64, 32);
    // The Apple presenter's ladder: an IOSurface first, whether or not a
    // shared texture was ever allowed on this platform.
    for allow_shared in [false, true] {
        let pool = TargetPool::build(&cx.device, size, &capabilities, allow_shared, TARGET_SLOTS)
            .expect("an IOSurface pool");
        assert_eq!(pool.plan(), PoolPlan::IoSurface);
        assert!(
            pool.slots
                .iter()
                .all(|slot| matches!(slot.backing, TargetBacking::IoSurface { .. }))
        );
        let facts = pool.facts();
        assert_eq!(facts.present_mode, PresentMode::IoSurface);
        assert!(facts.zero_copy);
        assert_eq!(facts.readback_bytes, 0);
    }
    // A format the IOSurface path cannot present is an explicit error: a
    // production native presenter never reads the frame back.
    let mut other_capabilities = capabilities;
    other_capabilities.format = wgpu::TextureFormat::Rgba8Unorm;
    let result = TargetPool::build(&cx.device, size, &other_capabilities, false, TARGET_SLOTS);
    #[cfg(any(feature = "readback-frames", test))]
    {
        let pool = result.expect("a readback pool");
        assert_eq!(pool.plan(), PoolPlan::Readback);
        assert!(
            pool.slots
                .iter()
                .all(|slot| matches!(slot.backing, TargetBacking::Readback { .. }))
        );
        let facts = pool.facts();
        assert_eq!(facts.present_mode, PresentMode::Readback);
        assert!(!facts.zero_copy);
        let padded_bytes_per_row =
            (size.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        assert_eq!(
            facts.readback_bytes,
            u64::from(padded_bytes_per_row) * u64::from(size.height)
        );
        assert_eq!(facts.target, size);
        assert_eq!(facts.pool_slots, TARGET_SLOTS as u32);
        assert_eq!(facts.pool_in_flight, 0);
    }
    #[cfg(not(any(feature = "readback-frames", test)))]
    {
        let Err(error) = result else {
            panic!("a format the IOSurface path cannot present must be an error");
        };
        assert_eq!(
            error.code,
            nsh_render_core::protocol::codes::FEATURE_UNAVAILABLE
        );
    }
}
