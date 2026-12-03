//! Device-loss notices and the diagnostic that forces one.

use std::sync::atomic::Ordering;

use crate::device::{DomainState, WgpuDeviceDomain, lock};

/// One device-loss report, stored by the lost callback for the workers.
#[derive(Debug, Clone)]
pub(crate) struct LostNotice {
    pub(crate) generation: u64,
    pub(crate) reason: wgpu::DeviceLostReason,
    pub(crate) message: String,
}

impl WgpuDeviceDomain {
    /// Whether the device of `generation` reported itself lost.
    pub(crate) fn device_lost_since(&self, generation: u64) -> bool {
        self.inner.lost_generation.load(Ordering::Acquire) >= generation
    }

    /// The stored loss report for `generation`, if that is the one recorded.
    pub(crate) fn lost_details(&self, generation: u64) -> Option<LostNotice> {
        let details = lock(&self.inner.lost_details);
        details
            .clone()
            .filter(|notice| notice.generation == generation)
    }

    /// Diagnostics: destroys the domain's current device, as a real device
    /// loss would. Returns false when no device exists yet. Workers notice
    /// through the same lost notice and `Wake` as a real loss.
    #[doc(hidden)]
    pub fn force_device_lost(&self) -> bool {
        let shared = {
            let state = lock(&self.inner.state);
            match &*state {
                DomainState::Ready(shared) => shared.clone(),
                _ => return false,
            }
        };
        // Record the notice before destroying the device so any worker
        // checking `restart_cause` sees the loss before its buffers enter
        // wgpu's destroyed state. `Device::poll` would deliver the lost
        // callback, but a hidden worker blocks and never polls, so wake
        // every worker directly too.
        *lock(&self.inner.lost_details) = Some(LostNotice {
            generation: shared.generation,
            reason: wgpu::DeviceLostReason::Destroyed,
            message: "the device was destroyed through the domain's diagnostic".to_owned(),
        });
        self.inner
            .lost_generation
            .fetch_max(shared.generation, Ordering::Release);
        shared.device.destroy();
        self.wake_workers();
        true
    }
}
