//! Ordered business updates and the bounded queue that delivers them.

use std::sync::Arc;

use serde_json::Value as JsonValue;

use crate::error::RenderError;
use crate::input::{PointerPhase, RenderInput};

/// A thread-safe destination for a view's ordered updates and input.
///
/// This is the bridge's update channel, open to any source: the host
/// forwards the view's props, commands and input to whatever
/// [`crate::AttachedView::updates`] returns, and drops them when that is
/// `None`.
pub type UpdateSink = Arc<dyn Fn(RenderUpdate) + Send + Sync + 'static>;

/// The bound a bare renderer reports for [`Renderer::update_capacity`]
/// — the same default the backends' workers use.
///
/// [`Renderer::update_capacity`]: crate::Renderer::update_capacity
pub const DEFAULT_UPDATE_CAPACITY: usize = 4096;

/// An ordered update delivered to a view's update channel.
///
/// Props, animated values and the camera generation are *state*: a later
/// write to the same name supersedes an earlier one, so adjacent writes of
/// one name may coalesce into the latest (a `None` prop value, a removal,
/// is the latest write too). Commands and input are *events*: each carries
/// its own moment and
/// they must arrive in order, so they never coalesce and act as barriers
/// between the updates around them — the one exception is adjacent pointer
/// moves of one pointer with an identical button, modifier and device
/// context, which coalesce losslessly (the latest position wins, the
/// distance travelled accumulates).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum RenderUpdate {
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
    /// The application's camera generation changed.
    ///
    /// This is a tag, not an event: it travels with the ordered update
    /// stream so a pick issued while handling the updates around it can
    /// carry the generation it was computed against. It is state, so
    /// adjacent generations coalesce into the latest, like a prop.
    CameraGeneration(u64),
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

impl RenderUpdate {
    /// Reads this update as a write to the prop `name`: `Some(Some(value))`
    /// sets it, `Some(None)` removes it, and `None` means this update is
    /// not a write to `name`.
    ///
    /// Names stay strings and values stay JSON, because that is what the
    /// wire carries; the accessors are the daily convenience over matching
    /// raw variants, not a schema.
    pub fn prop(&self, name: &str) -> Option<Option<&JsonValue>> {
        match self {
            Self::Prop { name: prop, value } if &**prop == name => Some(value.as_ref()),
            _ => None,
        }
    }

    /// Reads this update as the command `name`: its arguments, or `None`
    /// when this update is not that command.
    pub fn command(&self, name: &str) -> Option<&JsonValue> {
        match self {
            Self::Command {
                name: command,
                args,
            } if &**command == name => Some(args),
            _ => None,
        }
    }

    /// The input this update carries, or `None` when it is not input.
    pub fn input(&self) -> Option<&RenderInput> {
        match self {
            Self::Input(input) => Some(input),
            _ => None,
        }
    }

    /// Reads this update as the animated number `name`: its new value, or
    /// `None` when this update is not that animated number.
    pub fn animated_number(&self, name: &str) -> Option<f64> {
        match self {
            Self::AnimatedNumber { name: prop, value } if &**prop == name => Some(*value),
            _ => None,
        }
    }

    /// Reads this update as the animated color `name`: its new packed ARGB
    /// value (`0xAARRGGBB`), or `None` when this update is not that
    /// animated color.
    pub fn animated_color(&self, name: &str) -> Option<u32> {
        match self {
            Self::AnimatedColor { name: prop, value } if &**prop == name => Some(*value),
            _ => None,
        }
    }

    /// The camera generation this update carries, or `None` when it is not
    /// a camera-generation tag.
    pub fn camera_generation(&self) -> Option<u64> {
        match self {
            Self::CameraGeneration(generation) => Some(*generation),
            _ => None,
        }
    }
}

/// A bounded queue that preserves business-update order.
///
/// Coalescing follows the state/event split of [`RenderUpdate`], comparing
/// each new update with the last queued one only:
///
/// - Two adjacent `Prop` updates of one name coalesce into the latest
///   value; `AnimatedNumber` and `AnimatedColor` do the same per name, and
///   two adjacent `CameraGeneration` tags keep only the latest.
/// - Two adjacent moves of one pointer coalesce while the held buttons,
///   modifiers and device match, accumulating the distance travelled.
/// - Everything else — commands, input, different names, different kinds —
///   never coalesces: order is preserved and nothing is silently dropped,
///   so any such update is a barrier between two coalesceable ones.
///
/// Coalescing only ever shrinks the queue; the capacity semantics are
/// unchanged and a full queue reports `ERR_NSH_QUOTA_EXCEEDED`.
#[derive(Debug)]
pub struct UpdateQueue {
    updates: Vec<RenderUpdate>,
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
    pub fn push(&mut self, update: RenderUpdate) -> Result<(), RenderError> {
        if let Some(last) = self.updates.last_mut() {
            match (last, &update) {
                // Props are state: a later write to one name supersedes the
                // earlier one, so two adjacent writes coalesce into the
                // latest — a `None` (removal) is the latest write too.
                (
                    RenderUpdate::Prop { name, value },
                    RenderUpdate::Prop {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = next_value.clone();
                    return Ok(());
                }
                // Animated values are state the same way.
                (
                    RenderUpdate::AnimatedNumber { name, value },
                    RenderUpdate::AnimatedNumber {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = *next_value;
                    return Ok(());
                }
                (
                    RenderUpdate::AnimatedColor { name, value },
                    RenderUpdate::AnimatedColor {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = *next_value;
                    return Ok(());
                }
                // The camera generation is state: the latest tag wins.
                (
                    RenderUpdate::CameraGeneration(previous),
                    RenderUpdate::CameraGeneration(next),
                ) => {
                    *previous = *next;
                    return Ok(());
                }
                (
                    RenderUpdate::Input(RenderInput::Pointer(previous)),
                    RenderUpdate::Input(RenderInput::Pointer(next)),
                ) => {
                    // Two adjacent moves of one pointer coalesce only while the
                    // whole button/modifier/device context matches: a move of the
                    // left-button drag must never merge with one of the right
                    // button's. The position, pressure and tilt of the later
                    // sample win; the distance travelled accumulates.
                    let coalesce = previous.phase == PointerPhase::Move
                        && next.phase == PointerPhase::Move
                        && previous.pointer == next.pointer
                        && previous.buttons == next.buttons
                        && previous.modifiers == next.modifiers
                        && previous.device == next.device;
                    if coalesce {
                        previous.position = next.position;
                        previous.delta[0] += next.delta[0];
                        previous.delta[1] += next.delta[1];
                        previous.pressure = next.pressure;
                        previous.tilt = next.tilt;
                        return Ok(());
                    }
                }
                // Commands, input, different names and different kinds are
                // events or unrelated state: they keep their order and never
                // coalesce.
                _ => {}
            }
        }
        if self.updates.len() == self.capacity {
            return Err(RenderError::new(
                crate::protocol::codes::QUOTA_EXCEEDED,
                "the render update queue is full",
            ));
        }
        self.updates.push(update);
        Ok(())
    }

    /// Takes all pending updates in their original order.
    pub fn drain(&mut self) -> Vec<RenderUpdate> {
        std::mem::take(&mut self.updates)
    }

    /// Drops every pending update. Only a reset may do this: the
    /// application resends the state it still cares about afterwards.
    pub fn clear(&mut self) {
        self.updates.clear();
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
mod tests;
