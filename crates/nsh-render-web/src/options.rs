//! Construction options for the web render runtime.
//!
//! These are the values `WebSceneRuntime::request_with` takes; the
//! module compiles off WebAssembly too, so the option and its range check
//! are exercised by the host test run, not only by a browser.
//!

use nsh_render_core::{MAX_TARGET_SLOTS, MIN_TARGET_SLOTS, RenderError, TARGET_SLOTS};

use crate::recovery::RecoveryOptions;

/// Construction options for the web scene runtime.
///
/// Not linked: `WebSceneRuntime` only exists for wasm32 with the `renderer`
/// feature, so a link to it would break the host documentation build.
///
/// The frame pool's depth and the device-recovery bounds. The defaults,
/// [`TARGET_SLOTS`] and [`RecoveryOptions::default`], keep every existing
/// caller at the contract's depth and the native backend's recovery policy.
#[derive(Debug, Clone, Copy)]
pub struct WebOptions {
    slots: usize,
    recovery: RecoveryOptions,
}

impl Default for WebOptions {
    fn default() -> Self {
        Self {
            slots: TARGET_SLOTS,
            recovery: RecoveryOptions::default(),
        }
    }
}

impl WebOptions {
    /// Sets the frame-pool depth, rejecting a value outside
    /// [`MIN_TARGET_SLOTS`]`..=`[`MAX_TARGET_SLOTS`].
    ///
    /// The depth trades memory for throughput: each readback slot costs
    /// `width × height × 4` bytes, and a deeper pool raises the ceiling for
    /// a source that runs ahead of the display. The native wgpu backend
    /// makes the same choice with `WgpuOptions::with_slots`; this option is
    /// its web equivalent.
    ///
    /// Unsupported input is an error, never a clamp: a pool built at a
    /// different depth than the caller asked for would misreport the
    /// throughput ceiling the run measured.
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

    /// The frame-pool depth the runtime builds, in target slots.
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Sets the device-recovery bounds a lost WebGPU device retries under.
    pub fn with_recovery(mut self, recovery: RecoveryOptions) -> Self {
        self.recovery = recovery;
        self
    }

    /// The device-recovery bounds the runtime uses.
    pub fn recovery(&self) -> RecoveryOptions {
        self.recovery
    }

    /// Builds one worker's slot vector at the configured depth: every view
    /// allocates the same number of slots, and this is the only place that
    /// number is decided.
    // Only the WebAssembly runtime calls this; the host test exercises the
    // same decision, and the standalone web host (no `renderer` feature)
    // has no runtime, so both builds keep the method compiled but unused.
    #[cfg_attr(
        not(all(target_arch = "wasm32", feature = "renderer")),
        allow(dead_code)
    )]
    pub(crate) fn build_slots<T>(&self, mut make: impl FnMut() -> T) -> Vec<T> {
        (0..self.slots).map(|_| make()).collect()
    }

    /// The depth `RenderStats::pool_slots` reports, so a run can prove the
    /// pool it drew into.
    #[cfg_attr(
        not(all(target_arch = "wasm32", feature = "renderer")),
        allow(dead_code)
    )]
    pub(crate) fn stats_slots(&self) -> u32 {
        self.slots as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The WebGPU device is a browser promise and the runtime exists only on
    // WebAssembly, so this host test exercises the options and the slot
    // builder the runtime uses: the depth it builds is the depth it reports.

    #[test]
    fn a_six_slot_runtime_builds_and_reports_six() {
        let options = WebOptions::default()
            .with_slots(6)
            .expect("six slots is in range");
        let slots: Vec<()> = options.build_slots(|| ());
        assert_eq!(slots.len(), 6, "the worker builds six slots");
        assert_eq!(options.stats_slots(), 6, "the statistics report six");
        assert_eq!(options.slots(), 6, "the runtime reports six");
    }

    #[test]
    fn the_depth_defaults_to_the_contract_constant() {
        assert_eq!(WebOptions::default().slots(), TARGET_SLOTS);
    }

    #[test]
    fn the_recovery_bounds_default_and_can_be_replaced() {
        assert_eq!(WebOptions::default().recovery(), RecoveryOptions::default());
        let recovery = RecoveryOptions {
            max_attempts: 9,
            ..RecoveryOptions::default()
        };
        assert_eq!(
            WebOptions::default().with_recovery(recovery).recovery(),
            recovery
        );
    }

    #[test]
    fn a_depth_outside_the_range_is_rejected_not_clamped() {
        for slots in [0, 1, MAX_TARGET_SLOTS + 1, usize::MAX] {
            let error = WebOptions::default()
                .with_slots(slots)
                .expect_err("an out-of-range depth is rejected");
            assert_eq!(
                error.code,
                nsh_render_core::protocol::codes::INVALID_OPERATION
            );
        }
    }
}
