//! Recovery diagnostics: the forced-failure switches and the bounded
//! restart policy.

use std::time::{Duration, Instant};

use crossbeam_channel::RecvTimeoutError;

use nsh_render_core::RenderError;

use super::Worker;
use crate::{RenderEvent, WgpuScene, codes, event};

/// Forced-failure switches for recovery diagnostics, read once at spawn.
/// Both are off by default and exist to exercise recovery on demand:
///
/// - `NSH_RENDER_FORCE_DEVICE_LOST=<serial>` destroys the device right after
///   frame `serial` is submitted, driving the real device-loss path
///   (`wgpu::Device::destroy` → the domain's lost callback → a restart).
/// - `NSH_RENDER_FORCE_SETUP_FAILURE=<n>` fails the worker's n-th `setup`
///   call (1-based, counting recovery retries) with
///   `ERR_NSH_RENDER_FORCED_FAILURE` instead of running it.
pub(crate) struct Diagnostics {
    pub(crate) force_device_lost_at: Option<u64>,
    pub(crate) force_setup_failure_at: Option<u64>,
    pub(crate) forced_loss_fired: bool,
    pub(crate) setup_calls: u64,
}

impl Diagnostics {
    pub(crate) fn from_env() -> Self {
        Self {
            force_device_lost_at: env_serial("NSH_RENDER_FORCE_DEVICE_LOST"),
            force_setup_failure_at: env_serial("NSH_RENDER_FORCE_SETUP_FAILURE"),
            forced_loss_fired: false,
            setup_calls: 0,
        }
    }
}

fn env_serial(name: &str) -> Option<u64> {
    let value = std::env::var_os(name)?;
    match value.to_str().and_then(|value| value.parse::<u64>().ok()) {
        Some(serial) => Some(serial),
        None => {
            log::warn!("ignoring {name}={value:?}: expected a frame serial");
            None
        }
    }
}

impl<S: WgpuScene> Worker<S> {
    /// A lost device, a domain device replaced by another scene, or `None`
    /// when the current generation is healthy.
    pub(crate) fn restart_cause(&self) -> Option<RenderError> {
        let generation = self.generation.as_ref()?;
        let number = generation.cx.generation;
        if self.domain.device_lost_since(number) {
            let message = self.domain.lost_details(number).map_or_else(
                || "the GPU device was lost".to_owned(),
                |notice| {
                    format!(
                        "the GPU device was lost ({:?}): {}",
                        notice.reason, notice.message
                    )
                },
            );
            return Some(RenderError::new(codes::DEVICE_LOST, message));
        }
        if self.domain.current_generation() != number {
            return Some(RenderError::new(
                codes::DEVICE_LOST,
                "the shared device was replaced by another scene in this domain",
            ));
        }
        None
    }

    /// Bounds the restart budget, then runs one recovery episode. A
    /// generation that died before `stable_for` counts against the budget, so
    /// a device dying right after every recovery stops the worker with one
    /// terminal error instead of spinning.
    pub(crate) fn restart(&mut self, cause: RenderError) {
        let stable = self.generation.as_ref().is_some_and(|generation| {
            generation.established.elapsed() >= self.options.recovery.stable_for()
        });
        self.restart_streak = if stable { 1 } else { self.restart_streak + 1 };
        if self.restart_streak > self.options.recovery.max_attempts {
            (self.event_sink)(RenderEvent::Error(RenderError::new(
                codes::RECOVERY_EXHAUSTED,
                format!(
                    "the device restarted {} times without a stable generation; giving up; last failure: {cause}",
                    self.restart_streak
                ),
            )));
            self.running = false;
            return;
        }
        if !self.recover(cause) {
            self.running = false;
        }
    }

    /// One recovery episode: report the cause, drop the old generation, then
    /// retry `establish` with exponential backoff until it succeeds, the
    /// attempts run out, or the worker is asked to stop. Returns false when
    /// the worker must stop.
    fn recover(&mut self, cause: RenderError) -> bool {
        let restarting = self.generation.is_some();
        log::warn!(
            "render worker of domain {} restarting: {cause}",
            self.domain.id()
        );
        (self.event_sink)(RenderEvent::Error(cause.clone()));
        // Dropping the generation drops the target pool, the texel
        // readback service with its staging buffers, and the completion
        // channel: in-flight callbacks of the dead device go nowhere, a
        // buffer of the old device is never reused, and a result of the old
        // generation is never delivered.
        self.generation = None;
        let recovery = self.options.recovery;
        let mut attempt = 0;
        loop {
            if attempt > 0 && !self.wait(recovery.backoff(attempt + 1)) {
                return false;
            }
            attempt += 1;
            match self.establish() {
                Ok(()) => {
                    if restarting {
                        event::emit(
                            &self.event_sink,
                            &event::DeviceRecovered {
                                generation: self.previous_generation,
                                attempts: attempt,
                                cause: cause.code,
                            },
                        );
                    }
                    return true;
                }
                Err(error) => {
                    log::warn!(
                        "recovery attempt {attempt}/{} failed: {error}",
                        recovery.max_attempts
                    );
                    if attempt >= recovery.max_attempts {
                        (self.event_sink)(RenderEvent::Error(RenderError::new(
                            codes::RECOVERY_EXHAUSTED,
                            format!(
                                "device recovery gave up after {attempt} attempts; last failure: {error}"
                            ),
                        )));
                        return false;
                    }
                }
            }
        }
    }

    /// Waits out one backoff step while keeping messages flowing, so resizes
    /// and updates arriving during recovery are neither lost nor reordered.
    /// Returns false when shutdown was requested.
    fn wait(&mut self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        loop {
            if self.shutdown.load(std::sync::atomic::Ordering::Acquire) {
                self.running = false;
                return false;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            match self.rx.recv_timeout(remaining) {
                Ok(message) => self.apply_message(message),
                Err(RecvTimeoutError::Timeout) => {
                    // No message arrived in this backoff step: apply a reset
                    // still pending on the control plane before returning,
                    // so the first post-reset update the next turn sees is
                    // queued after it, never wiped by it.
                    if let Some(epoch) = self.control.take_reset_request() {
                        self.apply_reset();
                        self.applied_reset_epoch = self.applied_reset_epoch.max(epoch);
                    }
                    return true;
                }
                Err(RecvTimeoutError::Disconnected) => self.running = false,
            }
            // A reset that could not enter a full channel travels on the
            // control plane. Apply it here, before any later backoff turn,
            // so an update sent after it (same or newer epoch) cannot be
            // wiped by a deferred reset when recovery finishes.
            if let Some(epoch) = self.control.take_reset_request() {
                self.apply_reset();
                self.applied_reset_epoch = self.applied_reset_epoch.max(epoch);
            }
            if !self.running {
                return false;
            }
        }
    }
}
