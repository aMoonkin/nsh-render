//! The domain's configuration and its recovery bounds.

use std::time::Duration;

use nsh_render_core::{MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, RenderError, TARGET_SLOTS};
#[cfg(target_os = "windows")]
use nsh_render_runtime::AdapterPreference;
use nsh_render_runtime::RenderOptions;

use crate::capabilities::TargetPreference;
use crate::device::AdapterLuid;

/// Configuration shared by all scenes in one device domain.
#[derive(Debug, Clone)]
pub struct WgpuOptions {
    /// The wgpu backends the domain may create its device on.
    ///
    /// The default is backend policy: on Windows it is
    /// `wgpu::Backends::DX12` because the composition presenter opens the
    /// renderer's shared textures through its D3D11/D2D device, and only a
    /// D3D12 texture can be shared with it; elsewhere every native backend
    /// is open. This field is the escape hatch: a set value replaces the
    /// policy, e.g. to fall back to Vulkan on a Windows machine without
    /// D3D12.
    pub backends: wgpu::Backends,
    /// The adapter the domain must create its device on, as a Windows
    /// adapter LUID (`None`: wgpu's default selection). Creation then
    /// matches the enumerated adapters exactly and a missing match is an
    /// error, never a silent move to another GPU. Honored only on Windows;
    /// elsewhere a set value is logged once and ignored. The runtime pin
    /// from `WgpuDeviceDomain::pin_adapter` applies when this is `None`.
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
    /// The shared resource cache's memory budget, in bytes (`None`: no
    /// bound). The cache tracks the bytes each entry declares and evicts the
    /// least recently used entries no caller holds to stay inside it; an
    /// entry a live frame still references is never pulled out from under
    /// it.
    pub memory_budget: Option<u64>,
    /// The depth of every worker's frame pool, in target slots.
    ///
    /// The pool is the throughput ceiling of a source that runs ahead of the
    /// display: a slot is reusable only after its frame's release from the
    /// presenter, so the achievable rate is roughly `slots / present→free`.
    /// A deeper pool trades memory for that ceiling — each slot costs
    /// `width × height × 4` bytes of GPU memory — and the default
    /// [`TARGET_SLOTS`] suits a vsync-paced application, which never has
    /// more than a couple of frames in flight. Values outside
    /// [`MIN_TARGET_SLOTS`]`..=`[`MAX_TARGET_SLOTS`] are rejected by
    /// [`Self::with_slots`] and by the pool builder, never clamped: a
    /// silently different depth would misreport the ceiling the run
    /// measured.
    pub slots: usize,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            backends: default_backends(),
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
            memory_budget: None,
            slots: TARGET_SLOTS,
        }
    }
}

impl WgpuOptions {
    /// Sets the frame-pool depth, rejecting a value outside
    /// [`MIN_TARGET_SLOTS`]`..=`[`MAX_TARGET_SLOTS`].
    ///
    /// Unsupported input is an error, never a clamp: a pool built at a
    /// different depth than the caller asked for would make every reading
    /// of the throughput ceiling — and of `RenderStats::pool_slots` —
    /// describe a configuration the run did not use.
    pub fn with_slots(mut self, slots: usize) -> Result<Self, RenderError> {
        if !(MIN_TARGET_SLOTS..=MAX_TARGET_SLOTS).contains(&slots) {
            return Err(RenderError::invalid(format!(
                "the frame-pool depth must be between {MIN_TARGET_SLOTS} and \
                 {MAX_TARGET_SLOTS} slots, not {slots}"
            )));
        }
        self.slots = slots;
        Ok(self)
    }

    /// Sets the shared resource cache's memory budget in bytes.
    pub fn with_memory_budget(mut self, bytes: u64) -> Self {
        self.memory_budget = Some(bytes);
        self
    }
}

impl From<RenderOptions> for WgpuOptions {
    /// Maps the application's backend-neutral wishes onto this backend's
    /// options: the sample count becomes the target preference's sample
    /// count, and a Windows adapter LUID becomes the adapter pin. Every
    /// other option keeps the backend's default, including the Windows
    /// D3D12 backend policy.
    fn from(options: RenderOptions) -> Self {
        let mut wgpu = Self::default();
        wgpu.target.sample_count = options.sample_count;
        wgpu.target.color_space = options.color_space;
        wgpu.target.alpha = options.alpha;
        #[cfg(target_os = "windows")]
        if let AdapterPreference::Luid(luid) = options.adapter {
            wgpu.adapter = Some(luid);
        }
        wgpu
    }
}

/// The default backend policy. On Windows a D3D12 device is the only one
/// the composition presenter can share textures with (it opens them through
/// a D3D11/D2D device), so DX12 is the default there; elsewhere every
/// native backend stays open. `WgpuOptions::backends` overrides it.
fn default_backends() -> wgpu::Backends {
    #[cfg(target_os = "windows")]
    {
        wgpu::Backends::DX12
    }
    #[cfg(not(target_os = "windows"))]
    {
        wgpu::Backends::PRIMARY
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frame_pool_depth_defaults_to_the_contract_constant() {
        assert_eq!(WgpuOptions::default().slots, TARGET_SLOTS);
    }

    #[test]
    fn the_slots_builder_accepts_the_range_and_rejects_the_rest() {
        for slots in MIN_TARGET_SLOTS..=MAX_TARGET_SLOTS {
            let options = WgpuOptions::default()
                .with_slots(slots)
                .expect("an in-range depth");
            assert_eq!(options.slots, slots);
        }
        for slots in [0, 1, MAX_TARGET_SLOTS + 1, usize::MAX] {
            let error = WgpuOptions::default()
                .with_slots(slots)
                .expect_err("an out-of-range depth is rejected");
            assert_eq!(
                error.code,
                nsh_render_core::protocol::codes::INVALID_OPERATION
            );
        }
    }

    #[test]
    fn render_options_map_onto_the_target_preference() {
        let options = WgpuOptions::from(RenderOptions::default());
        assert_eq!(options.target.sample_count, 1);
        let mut requested = RenderOptions::default();
        requested.sample_count = 4;
        assert_eq!(WgpuOptions::from(requested).target.sample_count, 4);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn the_windows_default_is_dx12_and_a_luid_becomes_the_pin() {
        let options = WgpuOptions::default();
        assert_eq!(options.backends, wgpu::Backends::DX12);
        assert_eq!(options.adapter, None);
        let luid = AdapterLuid::new(1, 2);
        // `RenderOptions` is non-exhaustive: fields are set on a default.
        let mut requested = RenderOptions::default();
        requested.adapter = AdapterPreference::Luid(luid);
        assert_eq!(WgpuOptions::from(requested).adapter, Some(luid));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn the_default_leaves_every_native_backend_open() {
        let options = WgpuOptions::default();
        assert_eq!(options.backends, wgpu::Backends::PRIMARY);
        assert_eq!(options.adapter, None);
    }
}
