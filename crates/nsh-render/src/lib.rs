//! Backend-neutral contracts for application-controlled native render views.
//!
//! The crate deliberately knows nothing about wgpu, a window system or NSH's
//! engine. Rendering backends and platform presenters build on these types.

use std::{fmt, sync::Arc};

use serde_json::Value as JsonValue;

/// An ordered business update delivered to a scene before its next frame.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum SceneUpdate {
    /// A native-component property changed. `None` removes it.
    Prop {
        /// The application-defined property name.
        name: Arc<str>,
        /// The new small data value.
        value: Option<JsonValue>,
    },
    /// An animated number changed without a JavaScript round trip.
    AnimatedNumber {
        /// The property name.
        name: Arc<str>,
        /// The new number.
        value: f64,
    },
    /// An animated packed ARGB color changed without a JavaScript round trip.
    AnimatedColor {
        /// The property name.
        name: Arc<str>,
        /// The color as `0xAARRGGBB`.
        value: u32,
    },
    /// An imperative application command.
    Command {
        /// The application-defined command name.
        name: Arc<str>,
        /// The command arguments.
        args: JsonValue,
    },
    /// Native viewport input.
    Input(RenderInput),
}

/// Native input routed to a render view without a JavaScript round trip.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum RenderInput {
    /// A pointer transition in logical view coordinates.
    Pointer {
        /// The transition phase.
        phase: PointerPhase,
        /// The position in logical points, from the view's top left.
        position: [f32; 2],
        /// The movement since the previous sample, in logical points.
        delta: [f32; 2],
    },
    /// A wheel or trackpad scroll in logical points.
    Scroll {
        /// The pointer position in logical points.
        position: [f32; 2],
        /// The scroll distance in logical points.
        delta: [f32; 2],
        /// Whether this came from a precision device.
        precise: bool,
    },
}

/// A pointer transition's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointerPhase {
    /// A drag started.
    Down,
    /// The pointer moved.
    Move,
    /// A drag ended.
    Up,
}

/// A physical render-target extent.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalSize {
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
}

impl PhysicalSize {
    /// Creates a non-zero target extent.
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Whether rendering is suspended because either axis is empty.
    pub fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// A complete premultiplied-RGBA frame ready for a platform presenter.
#[derive(Debug, Clone, Default)]
pub struct RenderFrame {
    /// Tightly packed RGBA8 pixels.
    pub pixels: Vec<u8>,
    /// The frame's physical extent.
    pub size: PhysicalSize,
    /// A monotonically increasing render serial.
    pub serial: u64,
    /// The device/context generation that produced the frame.
    pub generation: u64,
}

/// Frame and tick counters reported by the default wgpu worker.
///
/// The tick counters describe the worker's frame clock: `ticks` counts the
/// vsync ticks the worker received, `rendered` the frames those ticks
/// produced, and the `skipped_*` counters the ticks that produced none, by
/// reason. `tick_timestamp` and `tick_interval` are the clock time (in the
/// platform clock's seconds) and period of the last tick; `effective_rate`
/// is the measured render rate in frames per second over the trailing
/// second of ticks.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct RenderStats {
    /// Frames submitted to wgpu.
    pub submitted: u64,
    /// Frames delivered to the presenter.
    pub displayed: u64,
    /// Drawing requests coalesced because a newer one superseded them.
    pub coalesced: u64,
    /// Vsync ticks received from the domain's clock.
    pub ticks: u64,
    /// Frames rendered in response to ticks.
    pub rendered: u64,
    /// Ticks skipped because the viewport was invisible or zero-sized.
    pub skipped_invisible: u64,
    /// Ticks skipped because the frame-rate cap held back a render.
    pub skipped_capped: u64,
    /// Ticks that found every target slot busy: the frame is owed and
    /// retried on the completion poll's cadence, so a slow display side
    /// defers frames instead of dropping them.
    pub skipped_busy: u64,
    /// The last tick's platform clock timestamp, in seconds.
    pub tick_timestamp: f64,
    /// The last tick's period, in seconds.
    pub tick_interval: f64,
    /// The measured render rate over the trailing second, in frames per
    /// second.
    pub effective_rate: f32,
}

/// The largest payload one readback request may ask for, in bytes
/// (`size.width * size.height * bytes_per_texel`). Larger requests are
/// rejected with `ERR_NSH_RENDER_READBACK_TOO_LARGE`.
pub const MAX_READBACK_BYTES: u32 = 64 * 1024;

/// A request to read back a rectangle of texels from a render texture.
///
/// The framework only moves bytes: which object a texel belongs to is the
/// application's business. The copy is recorded into the same submission as
/// the frame that carries the request, so the delivered bytes are exactly
/// what that frame contained; delivery follows asynchronously, one to three
/// frames later, with no sub-frame promise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadbackRequest {
    /// A caller-chosen identifier, echoed back unchanged in the result.
    pub request: u64,
    /// The rectangle's top-left texel in the source texture.
    pub origin: [u32; 2],
    /// The rectangle's extent in texels. Must not be empty.
    pub size: PhysicalSize,
}

/// The delivered result of a [`ReadbackRequest`].
#[derive(Debug, Clone)]
pub struct ReadbackResult {
    /// The request identifier, echoed unchanged.
    pub request: u64,
    /// The device generation of the frame the request was recorded in.
    pub generation: u64,
    /// The serial of the frame the request was recorded in.
    pub serial: u64,
    /// The rectangle's top-left texel in the source texture.
    pub origin: [u32; 2],
    /// The rectangle's extent in texels.
    pub size: PhysicalSize,
    /// The byte count of one texel in `bytes`.
    pub bytes_per_texel: u32,
    /// The rectangle's texels, tightly packed with no row-alignment
    /// padding, rows ordered top to bottom.
    pub bytes: Vec<u8>,
}

/// Presenter-side staleness check for `(serial, generation)` frames.
///
/// Device recovery bumps the generation while the worker keeps serials
/// increasing, so a frame is current only when it belongs to the newest
/// generation seen and does not go backwards within it. A frame from an
/// older generation must never reach the presenter: `accept` drops it here.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameGate {
    generation: u64,
    serial: u64,
}

impl FrameGate {
    /// Accepts a frame iff it is not stale: a newer generation always wins;
    /// within one generation the serial must not go backwards. The latest
    /// accepted `(generation, serial)` is remembered.
    pub fn accept(&mut self, serial: u64, generation: u64) -> bool {
        let current = generation > self.generation
            || (generation == self.generation && serial >= self.serial);
        if current {
            self.generation = generation;
            self.serial = serial;
        }
        current
    }
}

/// A render error with a stable machine-readable code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderError {
    /// A stable error code.
    pub code: &'static str,
    /// Human-readable diagnostic context.
    pub message: String,
}

impl RenderError {
    /// Creates an error.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Creates a capability error.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", message)
    }

    /// Creates an invalid-operation error.
    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new("ERR_NSH_RENDER_INVALID_OPERATION", message)
    }
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for RenderError {}

/// A bounded queue that preserves business-update order.
///
/// Only adjacent moves of the same pointer may coalesce. All other updates
/// remain ordered and are never silently dropped.
#[derive(Debug)]
pub struct UpdateQueue {
    updates: Vec<SceneUpdate>,
    capacity: usize,
}

impl Default for UpdateQueue {
    fn default() -> Self {
        Self::new(4096)
    }
}

impl UpdateQueue {
    /// Creates a queue holding at most `capacity` updates.
    pub fn new(capacity: usize) -> Self {
        Self {
            updates: Vec::new(),
            capacity: capacity.max(1),
        }
    }

    /// Appends an update or reports an explicit quota error.
    pub fn push(&mut self, update: SceneUpdate) -> Result<(), RenderError> {
        if let (
            Some(SceneUpdate::Input(RenderInput::Pointer {
                phase: PointerPhase::Move,
                position: previous_position,
                delta: previous_delta,
            })),
            SceneUpdate::Input(RenderInput::Pointer {
                phase: PointerPhase::Move,
                position,
                delta,
            }),
        ) = (self.updates.last_mut(), &update)
        {
            *previous_position = *position;
            previous_delta[0] += delta[0];
            previous_delta[1] += delta[1];
            return Ok(());
        }
        if self.updates.len() == self.capacity {
            return Err(RenderError::new(
                "ERR_NSH_QUOTA_EXCEEDED",
                "the render update queue is full",
            ));
        }
        self.updates.push(update);
        Ok(())
    }

    /// Takes all pending updates in their original order.
    pub fn drain(&mut self) -> Vec<SceneUpdate> {
        std::mem::take(&mut self.updates)
    }

    /// The number of queued updates.
    pub fn len(&self) -> usize {
        self.updates.len()
    }

    /// Whether no update is pending.
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pointer(phase: PointerPhase, x: f32, dx: f32) -> SceneUpdate {
        SceneUpdate::Input(RenderInput::Pointer {
            phase,
            position: [x, 20.0],
            delta: [dx, 1.0],
        })
    }

    #[test]
    fn adjacent_pointer_moves_coalesce_without_losing_distance() {
        let mut queue = UpdateQueue::default();
        queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
        queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
        assert_eq!(queue.len(), 1);
        let drained = queue.drain();
        let [
            SceneUpdate::Input(RenderInput::Pointer {
                phase: PointerPhase::Move,
                position,
                delta,
            }),
        ] = drained.as_slice()
        else {
            panic!("one pointer move remains");
        };
        assert_eq!(*position, [14.0, 20.0]);
        assert_eq!(*delta, [6.0, 2.0]);
    }

    #[test]
    fn commands_are_barriers_to_coalescing() {
        let mut queue = UpdateQueue::default();
        queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
        queue
            .push(SceneUpdate::Command {
                name: "select".into(),
                args: JsonValue::Null,
            })
            .unwrap();
        queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn overflow_is_an_error_not_a_dropped_update() {
        let mut queue = UpdateQueue::new(1);
        queue.push(pointer(PointerPhase::Down, 0.0, 0.0)).unwrap();
        let error = queue.push(pointer(PointerPhase::Up, 1.0, 1.0)).unwrap_err();
        assert_eq!(error.code, "ERR_NSH_QUOTA_EXCEEDED");
        assert_eq!(queue.len(), 1);
    }

    #[test]
    fn frame_gate_drops_stale_serials_and_generations() {
        let mut gate = FrameGate::default();
        assert!(gate.accept(1, 1));
        assert!(gate.accept(2, 1));
        // An older serial of the same generation is out of order.
        assert!(!gate.accept(1, 1));
        // A restart bumps the generation; its frames win whatever the serial.
        assert!(gate.accept(3, 2));
        // A late frame from the superseded generation never reaches the
        // presenter, even with a serial higher than anything shown so far.
        assert!(!gate.accept(99, 1));
        assert!(gate.accept(4, 2));
    }
}
