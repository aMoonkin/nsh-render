//! The destruction worker tests.

use crate::gpu_profiler::GpuProfiler;
use crate::present::{PoolPlan, TargetPool};
use crate::texel_readback::TexelReadbackService;
use crate::worker::generation::{DeviceGeneration, PresentationPool};
use crate::*;

#[test]
fn dropping_a_generation_releases_adopted_textures_before_the_device() {
    // A shared-texture plan needs a D3D12 device: an NT handle cannot come
    // from another backend. The backend's Windows default is DX12 for
    // exactly this reason, so the default options are the test's options —
    // plus the software adapter, which is all a hosted runner has.
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        allow_software_adapter: true,
        ..WgpuOptions::default()
    });
    let events: EventSink = Arc::new(|_| {});
    let Ok(cx) = domain.acquire(0, events) else {
        // No D3D12 device at all (no adapter, or a software one the backend
        // refused): the plan this test is about cannot exist here.
        eprintln!("skipped: no D3D12 device for a shared-texture plan");
        return;
    };
    let size = PhysicalSize::new(64, 64);
    let capabilities = cx.capabilities();
    let Ok(pool) = TargetPool::build(&cx.device, size, &capabilities, true, TARGET_SLOTS) else {
        eprintln!("skipped: this adapter cannot export a shared texture");
        return;
    };
    assert_eq!(pool.plan(), PoolPlan::SharedTexture);
    let readback = TexelReadbackService::new(cx.device.clone());
    let profiler = GpuProfiler::new(&cx.device, &cx.queue, TARGET_SLOTS);
    let (completed_tx, completed) = crossbeam_channel::unbounded();
    let generation = DeviceGeneration {
        pool: PresentationPool::Owned(pool),
        readback,
        profiler,
        cx,
        established: Instant::now(),
        completed_tx,
        completed,
    };
    // A device destroyed under its adopted textures crashes; a clean
    // drop here is the behavior the refactor must preserve.
    drop(generation);
}
