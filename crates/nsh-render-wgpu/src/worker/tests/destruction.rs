//! The destruction worker tests.

use crate::present::{PoolPlan, TargetPool};
use crate::texel_readback::TexelReadbackService;
use crate::worker::generation::DeviceGeneration;
use crate::*;

#[test]
fn dropping_a_generation_releases_adopted_textures_before_the_device() {
    // A shared-texture plan needs a D3D12 device: an NT handle cannot
    // come from another backend, and the default leaves every backend
    // open. The demo's Windows host pins the same backend for the same
    // reason.
    let domain = WgpuDeviceDomain::new(WgpuOptions {
        backends: wgpu::Backends::DX12,
        ..WgpuOptions::default()
    });
    let events: EventSink = Arc::new(|_| {});
    let cx = domain.acquire(0, events).expect("a D3D12 test device");
    let size = PhysicalSize::new(64, 64);
    let capabilities = cx.capabilities();
    let pool = TargetPool::build(&cx.device, size, &capabilities, true);
    assert_eq!(pool.plan(), PoolPlan::SharedTexture);
    let readback = TexelReadbackService::new(cx.device.clone());
    let (completed_tx, completed) = crossbeam_channel::unbounded();
    let generation = DeviceGeneration {
        pool,
        readback,
        cx,
        shown: None,
        established: Instant::now(),
        completed_tx,
        completed,
    };
    // A device destroyed under its adopted textures crashes; a clean
    // drop here is the behavior the refactor must preserve.
    drop(generation);
}
