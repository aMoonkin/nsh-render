//! The domain's configuration and its recovery bounds.

use std::time::Duration;

use crate::capabilities::TargetPreference;
use crate::device::AdapterLuid;

/// Configuration shared by all scenes in one device domain.
#[derive(Debug, Clone)]
pub struct WgpuOptions {
    /// The wgpu backends the domain may create its device on. A platform
    /// whose presenter interoperates with a specific graphics API pins it
    /// (Windows: `wgpu::Backends::DX12`, which a D3D11/Direct2D host can
    /// share textures with); the default leaves every native backend open.
    pub backends: wgpu::Backends,
    /// The adapter the domain must create its device on, as a Windows
    /// adapter LUID (`None`: wgpu's default selection). Creation then
    /// matches the enumerated adapters exactly and a missing match is an
    /// error, never a silent move to another GPU. Honored only on Windows;
    /// elsewhere a set value is logged once and ignored. The runtime pin
    /// from [`WgpuDeviceDomain::pin_adapter`] applies when this is `None`.
    pub adapter: Option<AdapterLuid>,
    /// Requested adapter power preference.
    pub power_preference: wgpu::PowerPreference,
    /// Required wgpu features.
    pub required_features: wgpu::Features,
    /// Required wgpu limits.
    pub required_limits: wgpu::Limits,
    /// Allow a CPU adapter.
    pub allow_software_adapter: bool,
    /// Maximum target allocation dimension. This is a quota, not a shader cap.
    pub max_side: u32,
    /// Maximum ordered updates waiting in each worker channel.
    pub update_capacity: usize,
    /// Bounds and pacing for device recovery after a failure.
    pub recovery: RecoveryOptions,
    /// The application's preference for the final render target. The domain
    /// resolves it once at creation into the capabilities it actually
    /// grants (`WgpuDeviceDomain::capabilities`); a preference it cannot
    /// grant is downgraded and reported with a reason, never silently
    /// substituted.
    pub target: TargetPreference,
    /// The domain-level frame-rate cap in frames per second, applied to
    /// every viewport without its own `frameRate` prop (`None`: every
    /// vsync). The domain asks the platform's clock for the highest rate
    /// among its visible viewports, and each worker also skips a tick that
    /// arrives sooner than its own cap.
    pub frame_rate: Option<u32>,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            backends: wgpu::Backends::PRIMARY,
            adapter: None,
            power_preference: wgpu::PowerPreference::HighPerformance,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            allow_software_adapter: false,
            max_side: 8192,
            update_capacity: 4096,
            recovery: RecoveryOptions::default(),
            target: TargetPreference::default(),
            frame_rate: None,
        }
    }
}

/// Bounds and pacing for one worker's device recovery.
///
/// A failure (a lost device, a failing `setup`, a failed frame completion)
/// restarts the worker's device generation: `teardown`, a fresh adapter and
/// device, then `setup` again. Attempts within one restart are bounded by
/// `max_attempts` and spaced by an exponential backoff; a restart whose
/// generation died before `stable_for` counts against the same budget, so a
/// device that dies immediately after every recovery stops the worker with
/// one terminal error instead of spinning.
#[derive(Debug, Clone, Copy)]
pub struct RecoveryOptions {
    /// Maximum acquire/setup attempts per restart, and maximum restarts
    /// without a stable generation in between.
    pub max_attempts: u32,
    /// The wait before the second attempt, doubling between attempts.
    pub initial_backoff: Duration,
    /// The cap on the exponential backoff.
    pub max_backoff: Duration,
}

impl Default for RecoveryOptions {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            initial_backoff: Duration::from_millis(80),
            max_backoff: Duration::from_millis(1280),
        }
    }
}

impl RecoveryOptions {
    /// The wait before attempt `attempt` (1-based); the first attempt is
    /// immediate, then the backoff doubles up to `max_backoff`.
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        if attempt <= 1 {
            return Duration::ZERO;
        }
        let shift = (attempt - 2).min(20);
        self.initial_backoff
            .saturating_mul(1 << shift)
            .min(self.max_backoff)
    }

    /// A generation alive at least this long proves the restart stable and
    /// resets the restart budget.
    pub(crate) fn stable_for(&self) -> Duration {
        self.max_backoff.saturating_mul(8)
    }
}
