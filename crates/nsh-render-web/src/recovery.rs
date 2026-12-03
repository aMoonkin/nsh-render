//! The bounded recovery policy of one web device, and the device phase it
//! drives.
//!
//! Both are pure: the phase is generic over the GPU handle, so the transition
//! rules and the backoff schedule are exercised by the host test run, not
//! only in a browser. The WebAssembly runtime instantiates the phase with
//! its real device and drives the retries with a JS `setTimeout` promise.

use std::time::Duration;

use nsh_render_core::RenderError;

/// Bounds and pacing for a lost WebGPU device.
///
/// The browser cannot re-request a device synchronously, so a loss starts a
/// bounded retry loop: `max_attempts` acquisitions, spaced by an exponential
/// backoff, then one terminal
/// [`RECOVERY_EXHAUSTED`](nsh_render_core::protocol::codes::RECOVERY_EXHAUSTED)
/// error. The policy mirrors the native backend's recovery bounds so both
/// presenters behave alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryOptions {
    /// Maximum device acquisitions one loss episode attempts.
    pub max_attempts: u32,
    /// The wait before the second attempt; doubles between attempts.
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
    /// The wait before attempt `attempt` (1-based): the first attempt is
    /// immediate, then the backoff doubles up to [`Self::max_backoff`].
    #[cfg_attr(
        not(all(target_arch = "wasm32", feature = "renderer")),
        allow(dead_code)
    )]
    pub(crate) fn backoff(&self, attempt: u32) -> Duration {
        if attempt <= 1 {
            return Duration::ZERO;
        }
        let shift = (attempt - 2).min(20);
        self.initial_backoff
            .saturating_mul(1 << shift)
            .min(self.max_backoff)
    }
}

/// One web device's phase.
///
/// `D` is the GPU handle set, so the transitions are testable with a dummy
/// device on the host. The runtime's `WebDomainState` is
/// `DeviceState<WebDevice>`.
#[cfg_attr(
    not(all(target_arch = "wasm32", feature = "renderer")),
    allow(dead_code)
)]
pub(crate) enum DeviceState<D> {
    /// No device was requested yet. The first attach or tick starts the
    /// acquisition.
    Empty,
    /// An acquisition is in flight.
    Requesting,
    /// A device is usable; every frame is stamped with `generation`.
    Ready { device: D, generation: u64 },
    /// The device of `generation` was lost and recovery attempts are
    /// running; `attempts` counts the acquisitions that already failed.
    Recovering { generation: u64, attempts: u32 },
    /// Acquisition failed, or recovery spent its budget. Terminal; only a
    /// fresh runtime can try again.
    Failed(RenderError),
}

/// What a failed recovery attempt leaves to do.
#[cfg_attr(
    not(all(target_arch = "wasm32", feature = "renderer")),
    allow(dead_code)
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttemptOutcome {
    /// The budget admits another acquisition, now on attempt `attempt`.
    Retry { attempt: u32 },
    /// The budget is spent; the caller reports `RECOVERY_EXHAUSTED`.
    Exhausted { attempts: u32 },
    /// The state moved on (a newer device or a terminal failure): the caller
    /// stops silently.
    Stale,
}

#[cfg_attr(
    not(all(target_arch = "wasm32", feature = "renderer")),
    allow(dead_code)
)]
impl<D> DeviceState<D> {
    /// The generation this phase is responsible for: the ready device's, the
    /// recovering one's, or 0 before any device.
    // Exercised by the host tests; the WebAssembly runtime tracks the
    // generation it renders with separately.
    #[allow(dead_code)]
    pub(crate) fn generation(&self) -> u64 {
        match self {
            Self::Ready { generation, .. } | Self::Recovering { generation, .. } => *generation,
            _ => 0,
        }
    }

    /// Whether a recovery from `generation` is still running.
    pub(crate) fn is_recovering(&self, generation: u64) -> bool {
        matches!(
            self,
            Self::Recovering {
                generation: current,
                ..
            } if *current == generation
        )
    }

    /// Whether the phase is a ready device of `generation`.
    ///
    /// A readback or pick copy stamped with a generation is only current
    /// while the domain still has that exact device ready; after a loss the
    /// copy belongs to a device that no longer exists even before the
    /// worker's next tick notices the new generation.
    pub(crate) fn is_ready(&self, generation: u64) -> bool {
        matches!(
            self,
            Self::Ready {
                generation: current,
                ..
            } if *current == generation
        )
    }

    /// Starts a fresh acquisition, after a terminal failure or before the
    /// first device. Returns whether the caller must launch it.
    ///
    /// A ready, requesting or recovering phase is left alone: a request
    /// already in flight (or a device already usable) must not be replaced
    /// by a duplicate.
    pub(crate) fn begin_request(&mut self) -> bool {
        match self {
            Self::Empty | Self::Failed(_) => {
                *self = Self::Requesting;
                true
            }
            _ => false,
        }
    }

    /// Records the loss of `generation`. Only the current ready device can
    /// be lost: a report from an already-replaced generation is stale and
    /// ignored.
    pub(crate) fn note_loss(&mut self, generation: u64) -> bool {
        match self {
            Self::Ready {
                generation: current,
                ..
            } if *current == generation => {
                *self = Self::Recovering {
                    generation,
                    attempts: 0,
                };
                true
            }
            _ => false,
        }
    }

    /// Records one failed recovery attempt and reports what to do next.
    pub(crate) fn note_attempt(&mut self, generation: u64, max_attempts: u32) -> AttemptOutcome {
        match self {
            Self::Recovering {
                generation: current,
                attempts,
            } if *current == generation => {
                *attempts += 1;
                if *attempts >= max_attempts {
                    AttemptOutcome::Exhausted {
                        attempts: *attempts,
                    }
                } else {
                    AttemptOutcome::Retry { attempt: *attempts }
                }
            }
            _ => AttemptOutcome::Stale,
        }
    }

    /// Installs a freshly acquired device, replacing the recovering phase.
    // Exercised by the host tests; the runtime installs through its own
    // `install` path, which also arms the lost callback.
    #[allow(dead_code)]
    pub(crate) fn ready(&mut self, device: D, generation: u64) {
        *self = Self::Ready { device, generation };
    }
}

/// Whether a readback stamped with `generation` may still be presented or
/// answered by a worker at `worker_generation`.
///
/// Both halves matter: the worker keeps rendering with the generation it
/// last adopted, and the domain reports a lost device before that worker's
/// next tick adopts a replacement. A copy is current only while it matches
/// the worker *and* the domain still has that device ready.
#[cfg_attr(
    not(all(target_arch = "wasm32", feature = "renderer")),
    allow(dead_code)
)]
pub(crate) fn readback_is_current(
    worker_generation: u64,
    generation: u64,
    domain_ready: bool,
) -> bool {
    worker_generation == generation && domain_ready
}

#[cfg(test)]
mod tests {
    use super::*;

    type Phase = DeviceState<()>;

    fn ready(generation: u64) -> Phase {
        Phase::Ready {
            device: (),
            generation,
        }
    }

    fn failed() -> Phase {
        Phase::Failed(RenderError::new(
            nsh_render_core::protocol::codes::DEVICE_LOST,
            "test failure",
        ))
    }

    #[test]
    fn the_backoff_is_immediate_then_doubles_to_the_cap() {
        let options = RecoveryOptions {
            max_attempts: 6,
            initial_backoff: Duration::from_millis(50),
            max_backoff: Duration::from_millis(300),
        };
        assert_eq!(options.backoff(1), Duration::ZERO);
        assert_eq!(options.backoff(2), Duration::from_millis(50));
        assert_eq!(options.backoff(3), Duration::from_millis(100));
        assert_eq!(options.backoff(4), Duration::from_millis(200));
        assert_eq!(options.backoff(5), Duration::from_millis(300));
        assert_eq!(options.backoff(6), Duration::from_millis(300));
    }

    #[test]
    fn a_ready_device_moves_to_recovering_once() {
        let mut phase = ready(3);
        assert!(phase.note_loss(3), "the current generation is lost");
        assert_eq!(phase.generation(), 3);
        assert!(phase.is_recovering(3));
        assert!(!phase.note_loss(3), "a repeated loss report is stale");
        assert!(!phase.is_recovering(2), "an older generation is not ours");
    }

    #[test]
    fn a_stale_generation_never_displaces_a_newer_device() {
        let mut phase = ready(4);
        assert!(!phase.note_loss(2), "a report from generation 2 is stale");
        assert_eq!(phase.generation(), 4, "the ready device is untouched");
        assert!(matches!(phase, Phase::Ready { generation: 4, .. }));
    }

    #[test]
    fn attempts_are_bounded_and_then_exhausted() {
        let mut phase = ready(7);
        assert!(phase.note_loss(7));
        assert_eq!(
            phase.note_attempt(7, 3),
            AttemptOutcome::Retry { attempt: 1 }
        );
        assert_eq!(
            phase.note_attempt(7, 3),
            AttemptOutcome::Retry { attempt: 2 }
        );
        assert_eq!(
            phase.note_attempt(7, 3),
            AttemptOutcome::Exhausted { attempts: 3 }
        );
    }

    #[test]
    fn an_attempt_from_a_superseded_generation_is_stale() {
        let mut phase = ready(5);
        assert!(phase.note_loss(5));
        assert_eq!(
            phase.note_attempt(4, 3),
            AttemptOutcome::Stale,
            "a retry of the lost generation cannot touch a newer phase"
        );
        assert_eq!(phase.generation(), 5);
    }

    #[test]
    fn a_zero_budget_exhausts_on_the_first_failure() {
        let mut phase = ready(1);
        assert!(phase.note_loss(1));
        assert_eq!(
            phase.note_attempt(1, 0),
            AttemptOutcome::Exhausted { attempts: 1 }
        );
    }

    #[test]
    fn a_fresh_device_replaces_the_recovering_phase() {
        let mut phase = ready(2);
        assert!(phase.note_loss(2));
        phase.ready((), 3);
        assert_eq!(phase.generation(), 3);
        assert!(!phase.is_recovering(2), "the old episode is over");
    }

    #[test]
    fn a_terminal_failure_can_request_a_fresh_device_again() {
        // A failed runtime's `recover` must be able to acquire a device
        // again: the phase asks for one, then a successful acquisition
        // installs it.
        let mut phase = failed();
        assert!(phase.begin_request(), "a failure admits a fresh request");
        assert!(matches!(phase, Phase::Requesting));
        assert!(!phase.begin_request(), "one request is in flight");
        assert!(!phase.is_ready(1));
        phase.ready((), 1);
        assert!(phase.is_ready(1));
        assert!(!phase.is_ready(0), "only the installed generation");
    }

    #[test]
    fn a_ready_or_recovering_phase_is_not_requested_again() {
        let mut phase = Phase::Empty;
        assert!(phase.begin_request());

        let mut phase = ready(4);
        assert!(!phase.begin_request(), "a ready device needs no request");
        assert!(phase.is_ready(4));

        let mut phase = ready(5);
        assert!(phase.note_loss(5));
        assert!(!phase.begin_request(), "recovery is already running");
        assert!(phase.is_recovering(5));
    }

    #[test]
    fn a_readback_is_current_only_for_the_ready_domain_generation() {
        assert!(readback_is_current(3, 3, true));
        assert!(
            !readback_is_current(3, 3, false),
            "a lost device rejects its own generation's readback"
        );
        assert!(
            !readback_is_current(2, 3, true),
            "a worker that has not adopted the new device rejects it"
        );
        assert!(!readback_is_current(3, 2, true));
    }
}
