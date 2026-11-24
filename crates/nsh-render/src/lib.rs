//! Backend-neutral contracts for application-controlled native render views.
//!
//! The crate deliberately knows nothing about wgpu, a window system or NSH's
//! engine. Rendering backends and platform presenters build on these types.

use std::{fmt, sync::Arc};

use serde_json::Value as JsonValue;

/// An ordered business update delivered to a scene before its next frame.
///
/// Props and animated values are *state*: a later write to the same name
/// supersedes an earlier one, so adjacent writes of one name may coalesce
/// into the latest (a `None` prop value, a removal, is the latest write
/// too). Commands and input are *events*: each carries its own moment and
/// they must arrive in order, so they never coalesce and act as barriers
/// between the updates around them — the one exception is adjacent pointer
/// moves of one pointer with an identical button, modifier and device
/// context, which coalesce losslessly (the latest position wins, the
/// distance travelled accumulates).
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
///
/// All positions and deltas are logical points from the view's top left.
/// A receiver that needs physical texels (a picking readback, say)
/// multiplies by `WgpuContext::scale_factor`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum RenderInput {
    /// One pointer transition: a move, a button press or release, an
    /// enter or leave, or a cancellation.
    Pointer(PointerInput),
    /// A wheel or trackpad scroll in logical points.
    Scroll {
        /// The pointer position in logical points.
        position: [f32; 2],
        /// The scroll distance in logical points.
        delta: [f32; 2],
        /// Whether this came from a precision device.
        precise: bool,
        /// The modifiers held while scrolling.
        modifiers: Modifiers,
    },
    /// A trackpad pinch gesture. `magnification` is the change ratio of
    /// this sample (positive opens the pinch); `rotation` is the gesture's
    /// rotation in degrees, 0 until a host forwards it.
    Pinch {
        /// The gesture's phase.
        phase: GesturePhase,
        /// The pointer position in logical points.
        position: [f32; 2],
        /// The magnification change ratio of this sample.
        magnification: f32,
        /// The rotation in degrees, 0 until a host forwards it.
        rotation: f32,
    },
    /// A key transition. This carries the portable keymap only; text
    /// input and IME are deliberately not modelled.
    Key {
        /// The key's phase.
        phase: KeyPhase,
        /// The key, by its portable identity or raw platform code.
        key: Key,
        /// The modifiers held at the time of the transition.
        modifiers: Modifiers,
    },
    /// The viewport's keyboard focus changed.
    Focus {
        /// Whether the viewport is focused.
        focused: bool,
    },
    /// The pointer capture state changed: a captured pointer keeps
    /// reporting its drag to the view even outside the view's bounds.
    Capture {
        /// Whether the pointer is captured.
        captured: bool,
    },
}

/// One pointer transition, with the state of every button and modifier at
/// the moment it happened.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointerInput {
    /// The transition phase.
    pub phase: PointerPhase,
    /// The position in logical points, from the view's top left.
    pub position: [f32; 2],
    /// The movement since the previous sample, in logical points.
    pub delta: [f32; 2],
    /// The button a `Down` or `Up` transition belongs to, or the button a
    /// `Cancel` cancels. `Move`, `Enter` and `Leave` carry `None`.
    pub button: Option<PointerButton>,
    /// The buttons held at the moment the transition happened.
    pub buttons: ButtonMask,
    /// The modifiers held at the moment the transition happened.
    pub modifiers: Modifiers,
    /// Which pointer produced the transition (the mouse is `PointerId(0)`).
    pub pointer: PointerId,
    /// The kind of device that produced the transition.
    pub device: PointerDevice,
    /// The touch or pen pressure in `0.0..=1.0`, 0 for the mouse.
    pub pressure: f32,
    /// The pen tilt in `-1.0..=1.0` on both axes, `[0.0, 0.0]` for the
    /// mouse.
    pub tilt: [f32; 2],
}

impl PointerInput {
    /// Creates a transition of `phase` at `position` with every other
    /// field at its default: no button, no held buttons or modifiers, the
    /// mouse pointer, no pressure or tilt.
    pub fn new(phase: PointerPhase, position: [f32; 2]) -> Self {
        Self {
            phase,
            position,
            delta: [0.0, 0.0],
            button: None,
            buttons: ButtonMask::NONE,
            modifiers: Modifiers::default(),
            pointer: PointerId::default(),
            device: PointerDevice::default(),
            pressure: 0.0,
            tilt: [0.0, 0.0],
        }
    }
}

/// A pointer transition's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointerPhase {
    /// The pointer entered the view.
    Enter,
    /// The pointer left the view.
    Leave,
    /// A button was pressed.
    Down,
    /// The pointer moved.
    Move,
    /// A button was released.
    Up,
    /// The platform cancelled the transition (the window lost key status,
    /// the view was hidden or removed): an in-progress gesture must end.
    Cancel,
}

/// A pointer's button.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PointerButton {
    /// The primary (left) button.
    Left,
    /// The secondary (right) button.
    Right,
    /// The middle button.
    Middle,
    /// Another button, by its raw platform button number.
    Other(u16),
}

/// The set of pointer buttons held at a moment in time.
///
/// Bits 0–2 are the left, right and middle buttons; a raw button number
/// `n` of [`PointerButton::Other`] maps to bit `3 + n` while that fits in
/// 32 bits (`n < 29`). Higher raw numbers have no bit: `insert` ignores
/// them and `contains` reports them as not held.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ButtonMask(u32);

impl ButtonMask {
    /// No button held.
    pub const NONE: Self = Self(0);

    fn bit(button: PointerButton) -> Option<u32> {
        match button {
            PointerButton::Left => Some(1 << 0),
            PointerButton::Right => Some(1 << 1),
            PointerButton::Middle => Some(1 << 2),
            PointerButton::Other(n) if n < 29 => Some(1 << (3 + n)),
            PointerButton::Other(_) => None,
        }
    }

    /// Whether `button` is in the set.
    pub fn contains(self, button: PointerButton) -> bool {
        Self::bit(button).is_some_and(|bit| self.0 & bit != 0)
    }

    /// Adds `button` to the set.
    pub fn insert(&mut self, button: PointerButton) {
        if let Some(bit) = Self::bit(button) {
            self.0 |= bit;
        }
    }

    /// Whether no button is in the set.
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// The keyboard modifiers held at a moment in time.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Modifiers {
    /// Either Shift key.
    pub shift: bool,
    /// Either Control key.
    pub control: bool,
    /// Either Alt (Option) key.
    pub alt: bool,
    /// Either Meta (Command, Windows) key.
    pub meta: bool,
}

impl Modifiers {
    /// Whether no modifier is held.
    pub fn is_empty(self) -> bool {
        !self.shift && !self.control && !self.alt && !self.meta
    }
}

/// Identifies one pointer: the mouse is `PointerId(0)`; touch contacts
/// and pens take ids from 1.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PointerId(pub u32);

/// The kind of device behind a pointer.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PointerDevice {
    /// A mouse or trackpad pointer.
    #[default]
    Mouse,
    /// A pen or stylus.
    Pen,
    /// A touch contact.
    Touch,
}

/// A gesture's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum GesturePhase {
    /// The gesture started.
    Begin,
    /// The gesture's value changed.
    Change,
    /// The gesture ended or was cancelled.
    End,
}

/// A key transition's phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyPhase {
    /// The key was pressed.
    Down,
    /// The key repeated while held.
    Repeat,
    /// The key was released.
    Up,
}

/// A key of the portable keymap, or a raw platform key code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Key {
    /// The `A` key.
    A,
    /// The `B` key.
    B,
    /// The `C` key.
    C,
    /// The `D` key.
    D,
    /// The `E` key.
    E,
    /// The `F` key.
    F,
    /// The `G` key.
    G,
    /// The `H` key.
    H,
    /// The `I` key.
    I,
    /// The `J` key.
    J,
    /// The `K` key.
    K,
    /// The `L` key.
    L,
    /// The `M` key.
    M,
    /// The `N` key.
    N,
    /// The `O` key.
    O,
    /// The `P` key.
    P,
    /// The `Q` key.
    Q,
    /// The `R` key.
    R,
    /// The `S` key.
    S,
    /// The `T` key.
    T,
    /// The `U` key.
    U,
    /// The `V` key.
    V,
    /// The `W` key.
    W,
    /// The `X` key.
    X,
    /// The `Y` key.
    Y,
    /// The `Z` key.
    Z,
    /// The main-row digit key `0`.
    Digit0,
    /// The main-row digit key `1`.
    Digit1,
    /// The main-row digit key `2`.
    Digit2,
    /// The main-row digit key `3`.
    Digit3,
    /// The main-row digit key `4`.
    Digit4,
    /// The main-row digit key `5`.
    Digit5,
    /// The main-row digit key `6`.
    Digit6,
    /// The main-row digit key `7`.
    Digit7,
    /// The main-row digit key `8`.
    Digit8,
    /// The main-row digit key `9`.
    Digit9,
    /// The `F1` key.
    F1,
    /// The `F2` key.
    F2,
    /// The `F3` key.
    F3,
    /// The `F4` key.
    F4,
    /// The `F5` key.
    F5,
    /// The `F6` key.
    F6,
    /// The `F7` key.
    F7,
    /// The `F8` key.
    F8,
    /// The `F9` key.
    F9,
    /// The `F10` key.
    F10,
    /// The `F11` key.
    F11,
    /// The `F12` key.
    F12,
    /// The Escape key.
    Escape,
    /// The Return (Enter) key.
    Return,
    /// The Tab key.
    Tab,
    /// The Space bar.
    Space,
    /// The forward-delete key.
    Delete,
    /// The backward-delete (Backspace) key.
    Backspace,
    /// The left arrow key.
    Left,
    /// The right arrow key.
    Right,
    /// The up arrow key.
    Up,
    /// The down arrow key.
    Down,
    /// The Home key.
    Home,
    /// The End key.
    End,
    /// The Page Up key.
    PageUp,
    /// The Page Down key.
    PageDown,
    /// Either Shift key, reported by a modifier transition.
    Shift,
    /// Either Control key, reported by a modifier transition.
    Control,
    /// Either Alt (Option) key, reported by a modifier transition.
    Alt,
    /// Either Meta (Command, Windows) key, reported by a modifier transition.
    Meta,
    /// A key outside the portable keymap, by its raw platform key code.
    Other(u32),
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

/// How the finished frame reaches the screen.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PresentMode {
    /// Metal renders into an IOSurface that Core Animation composites.
    #[default]
    IoSurface,
    /// A shared texture handed to the compositor (Windows, later).
    SharedTexture,
    /// A DMA-BUF handed to the compositor (Linux, later).
    DmaBuf,
    /// A full-frame copy to the CPU, then a CGImage/bitmap.
    Readback,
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
///
/// The presenter fields describe the current target pool: which path a
/// frame takes to the screen (`present_mode` — a CPU readback is never
/// reported as zero-copy), the device generation producing the frames, the
/// pool's target extent and byte size, and its occupancy.
///
/// The `*_ms` timings are in **milliseconds** (unlike `tick_interval`,
/// which is in seconds). They are the average and the worst case over the
/// worker's last completed one-second diagnostic window — the same window
/// `effective_rate` and the pacing log line describe — not per-frame
/// values: a snapshot emitted mid-window carries the previous full window's
/// numbers, and a window without renders reads as zero.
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
    /// How finished frames currently reach the screen.
    pub present_mode: PresentMode,
    /// The device generation producing the frames (0 before the first).
    pub generation: u64,
    /// The target pool's physical extent.
    pub target: PhysicalSize,
    /// The byte count of one pooled target: width × height × the format's
    /// texel size.
    pub target_bytes: u64,
    /// The number of slots in the target pool.
    pub pool_slots: u32,
    /// The slots currently submitted and not yet collected.
    pub pool_in_flight: u32,
    /// Bytes this frame's presentation copies from the GPU to the CPU, in
    /// bytes. Always 0 on the IOSurface path; the whole padded target on
    /// the readback path.
    pub readback_bytes: u64,
    /// Average time to drain the update queue through `scene.update`, in
    /// milliseconds, over the last completed diagnostic second.
    pub update_ms: f64,
    /// The worst `update_ms` sample of that window, in milliseconds.
    pub update_ms_max: f64,
    /// Average CPU time from `scene.render` to `encoder.finish()`, in
    /// milliseconds, over the last completed diagnostic second.
    pub encode_ms: f64,
    /// The worst `encode_ms` sample of that window, in milliseconds.
    pub encode_ms_max: f64,
    /// Average time from submit until the presenter returned, in
    /// milliseconds, over the last completed diagnostic second.
    pub present_ms: f64,
    /// The worst `present_ms` sample of that window, in milliseconds.
    pub present_ms_max: f64,
    /// Average time from submit until the slot was picked again for a new
    /// frame (the whole slot cycle), in milliseconds, over the last
    /// completed diagnostic second.
    pub slot_cycle_ms: f64,
    /// The worst `slot_cycle_ms` sample of that window, in milliseconds.
    pub slot_cycle_ms_max: f64,
}

/// The `frameStats` event payload for [`RenderStats`], shared by every
/// platform presenter so all of them report the same keys.
///
/// `presentMode` names the zero-copy paths only when one is really in use:
/// a mode this build does not know yet is reported as `readback` rather
/// than as a zero-copy path it may not be.
pub fn stats_json(stats: RenderStats) -> JsonValue {
    let present_mode = match stats.present_mode {
        PresentMode::IoSurface => "iosurface",
        PresentMode::SharedTexture => "sharedTexture",
        PresentMode::DmaBuf => "dmaBuf",
        PresentMode::Readback => "readback",
        // A mode this build does not know yet: report it as readback
        // rather than as a zero-copy path it may not be. Unreachable only
        // because the defining crate sees every variant of the
        // `#[non_exhaustive]` enum; keep the fallback for the next one.
        #[allow(unreachable_patterns)]
        _ => "readback",
    };
    serde_json::json!({
        "submitted": stats.submitted,
        "displayed": stats.displayed,
        "coalesced": stats.coalesced,
        "ticks": stats.ticks,
        "rendered": stats.rendered,
        "skippedInvisible": stats.skipped_invisible,
        "skippedCapped": stats.skipped_capped,
        "skippedBusy": stats.skipped_busy,
        "tickTimestamp": stats.tick_timestamp,
        "tickInterval": stats.tick_interval,
        "effectiveRate": stats.effective_rate,
        "presentMode": present_mode,
        "generation": stats.generation,
        "targetWidth": stats.target.width,
        "targetHeight": stats.target.height,
        "targetBytes": stats.target_bytes,
        "poolSlots": stats.pool_slots,
        "poolInFlight": stats.pool_in_flight,
        "readbackBytes": stats.readback_bytes,
        "updateMs": stats.update_ms,
        "updateMsMax": stats.update_ms_max,
        "encodeMs": stats.encode_ms,
        "encodeMsMax": stats.encode_ms_max,
        "presentMs": stats.present_ms,
        "presentMsMax": stats.present_ms_max,
        "slotCycleMs": stats.slot_cycle_ms,
        "slotCycleMsMax": stats.slot_cycle_ms_max,
    })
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
/// Coalescing follows the state/event split of [`SceneUpdate`], comparing
/// each new update with the last queued one only:
///
/// - Two adjacent `Prop` updates of one name coalesce into the latest
///   value; `AnimatedNumber` and `AnimatedColor` do the same per name.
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
        if let Some(last) = self.updates.last_mut() {
            match (last, &update) {
                // Props are state: a later write to one name supersedes the
                // earlier one, so two adjacent writes coalesce into the
                // latest — a `None` (removal) is the latest write too.
                (
                    SceneUpdate::Prop { name, value },
                    SceneUpdate::Prop {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = next_value.clone();
                    return Ok(());
                }
                // Animated values are state the same way.
                (
                    SceneUpdate::AnimatedNumber { name, value },
                    SceneUpdate::AnimatedNumber {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = *next_value;
                    return Ok(());
                }
                (
                    SceneUpdate::AnimatedColor { name, value },
                    SceneUpdate::AnimatedColor {
                        name: next_name,
                        value: next_value,
                    },
                ) if **name == **next_name => {
                    *value = *next_value;
                    return Ok(());
                }
                (
                    SceneUpdate::Input(RenderInput::Pointer(previous)),
                    SceneUpdate::Input(RenderInput::Pointer(next)),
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
mod tests {
    use super::*;

    fn pointer(phase: PointerPhase, x: f32, dx: f32) -> SceneUpdate {
        let mut input = PointerInput::new(phase, [x, 20.0]);
        input.delta = [dx, 1.0];
        SceneUpdate::Input(RenderInput::Pointer(input))
    }

    fn held(button: PointerButton) -> ButtonMask {
        let mut mask = ButtonMask::NONE;
        mask.insert(button);
        mask
    }

    fn pointer_with(
        button: Option<PointerButton>,
        buttons: ButtonMask,
        modifiers: Modifiers,
        pointer: PointerId,
        device: PointerDevice,
    ) -> SceneUpdate {
        SceneUpdate::Input(RenderInput::Pointer(PointerInput {
            phase: PointerPhase::Move,
            position: [10.0, 20.0],
            delta: [2.0, 1.0],
            button,
            buttons,
            modifiers,
            pointer,
            device,
            pressure: 0.0,
            tilt: [0.0, 0.0],
        }))
    }

    fn alt() -> Modifiers {
        Modifiers {
            alt: true,
            ..Modifiers::default()
        }
    }

    #[test]
    fn adjacent_pointer_moves_coalesce_without_losing_distance() {
        let mut queue = UpdateQueue::default();
        queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
        queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
        assert_eq!(queue.len(), 1);
        let drained = queue.drain();
        let [SceneUpdate::Input(RenderInput::Pointer(input))] = drained.as_slice() else {
            panic!("one pointer move remains");
        };
        assert_eq!(input.position, [14.0, 20.0]);
        assert_eq!(input.delta, [6.0, 2.0]);
    }

    #[test]
    fn moves_of_one_drag_coalesce_and_take_the_latest_pressure() {
        let mut queue = UpdateQueue::default();
        queue
            .push(pointer_with(
                None,
                held(PointerButton::Left),
                Modifiers::default(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        let mut latest = PointerInput::new(PointerPhase::Move, [16.0, 24.0]);
        latest.delta = [4.0, 2.0];
        latest.buttons = held(PointerButton::Left);
        latest.pressure = 0.5;
        latest.tilt = [0.25, -0.5];
        queue
            .push(SceneUpdate::Input(RenderInput::Pointer(latest)))
            .unwrap();
        assert_eq!(queue.len(), 1);
        let drained = queue.drain();
        let [SceneUpdate::Input(RenderInput::Pointer(input))] = drained.as_slice() else {
            panic!("one pointer move remains");
        };
        assert_eq!(input.position, [16.0, 24.0]);
        assert_eq!(input.delta, [6.0, 3.0]);
        assert_eq!(input.pressure, 0.5);
        assert_eq!(input.tilt, [0.25, -0.5]);
    }

    #[test]
    fn moves_with_different_held_buttons_do_not_coalesce() {
        let mut queue = UpdateQueue::default();
        queue
            .push(pointer_with(
                None,
                held(PointerButton::Left),
                Modifiers::default(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        queue
            .push(pointer_with(
                None,
                held(PointerButton::Right),
                Modifiers::default(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn moves_with_different_modifiers_do_not_coalesce() {
        let mut queue = UpdateQueue::default();
        queue
            .push(pointer_with(
                None,
                held(PointerButton::Left),
                Modifiers::default(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        queue
            .push(pointer_with(
                None,
                held(PointerButton::Left),
                alt(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn moves_of_different_pointers_or_devices_do_not_coalesce() {
        let mut queue = UpdateQueue::default();
        queue
            .push(pointer_with(
                None,
                ButtonMask::NONE,
                Modifiers::default(),
                PointerId(0),
                PointerDevice::Mouse,
            ))
            .unwrap();
        queue
            .push(pointer_with(
                None,
                ButtonMask::NONE,
                Modifiers::default(),
                PointerId(1),
                PointerDevice::Touch,
            ))
            .unwrap();
        queue
            .push(pointer_with(
                None,
                ButtonMask::NONE,
                Modifiers::default(),
                PointerId(1),
                PointerDevice::Pen,
            ))
            .unwrap();
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn keys_focus_and_gestures_are_barriers_to_coalescing() {
        for barrier in [
            SceneUpdate::Input(RenderInput::Key {
                phase: KeyPhase::Down,
                key: Key::Space,
                modifiers: Modifiers::default(),
            }),
            SceneUpdate::Input(RenderInput::Focus { focused: true }),
            SceneUpdate::Input(RenderInput::Pinch {
                phase: GesturePhase::Change,
                position: [0.0, 0.0],
                magnification: 0.1,
                rotation: 0.0,
            }),
        ] {
            let mut queue = UpdateQueue::default();
            queue.push(pointer(PointerPhase::Move, 10.0, 2.0)).unwrap();
            queue.push(barrier).unwrap();
            queue.push(pointer(PointerPhase::Move, 14.0, 4.0)).unwrap();
            assert_eq!(queue.len(), 3, "a barrier stops coalescing");
        }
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
    fn adjacent_props_of_one_name_coalesce_to_the_latest_value() {
        let mut queue = UpdateQueue::default();
        let prop = |value: Option<&str>| SceneUpdate::Prop {
            name: "shading".into(),
            value: value.map(JsonValue::from),
        };
        queue.push(prop(Some("material"))).unwrap();
        queue.push(prop(Some("normals"))).unwrap();
        assert_eq!(queue.len(), 1);
        // A removal (`None`) is the latest write and wins too.
        queue.push(prop(None)).unwrap();
        assert_eq!(queue.len(), 1);
        let drained = queue.drain();
        let [SceneUpdate::Prop { name, value }] = drained.as_slice() else {
            panic!("one prop remains");
        };
        assert_eq!(&**name, "shading");
        assert_eq!(value, &None);
        // Different names are different state: no coalescing.
        queue.push(prop(Some("material"))).unwrap();
        queue
            .push(SceneUpdate::Prop {
                name: "frameRate".into(),
                value: Some(JsonValue::from(60)),
            })
            .unwrap();
        assert_eq!(queue.len(), 2);
        // A command between two same-name props is a barrier.
        queue
            .push(SceneUpdate::Command {
                name: "select".into(),
                args: JsonValue::Null,
            })
            .unwrap();
        queue.push(prop(Some("normals"))).unwrap();
        assert_eq!(queue.len(), 4);
    }

    #[test]
    fn animated_values_coalesce_per_name() {
        let mut queue = UpdateQueue::default();
        let number = |name: &str, value: f64| SceneUpdate::AnimatedNumber {
            name: name.into(),
            value,
        };
        let color = |name: &str, value: u32| SceneUpdate::AnimatedColor {
            name: name.into(),
            value,
        };
        queue.push(number("spin", 1.0)).unwrap();
        queue.push(number("spin", 2.5)).unwrap();
        queue.push(color("tint", 0xFF0000FF)).unwrap();
        queue.push(color("tint", 0xFF00FF00)).unwrap();
        // One name across different kinds is not one state: no coalescing.
        queue.push(number("tint", 1.0)).unwrap();
        // Different names do not coalesce either.
        queue.push(number("other", 2.0)).unwrap();
        assert_eq!(queue.len(), 4);
        let drained = queue.drain();
        let [first, second, third, fourth] = drained.as_slice() else {
            panic!("four updates remain: {drained:?}");
        };
        let SceneUpdate::AnimatedNumber { name, value } = first else {
            panic!("a number: {first:?}");
        };
        assert_eq!((&**name, *value), ("spin", 2.5));
        let SceneUpdate::AnimatedColor { name, value } = second else {
            panic!("a color: {second:?}");
        };
        assert_eq!((&**name, *value), ("tint", 0xFF00FF00));
        let SceneUpdate::AnimatedNumber { name, value } = third else {
            panic!("a number: {third:?}");
        };
        assert_eq!((&**name, *value), ("tint", 1.0));
        let SceneUpdate::AnimatedNumber { name, value } = fourth else {
            panic!("a number: {fourth:?}");
        };
        assert_eq!((&**name, *value), ("other", 2.0));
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
    fn the_button_mask_tracks_numbered_buttons_until_it_runs_out_of_bits() {
        let mut mask = ButtonMask::NONE;
        assert!(mask.is_empty());
        mask.insert(PointerButton::Left);
        mask.insert(PointerButton::Other(3));
        mask.insert(PointerButton::Other(28));
        assert!(mask.contains(PointerButton::Left));
        assert!(mask.contains(PointerButton::Other(3)));
        assert!(mask.contains(PointerButton::Other(28)));
        assert!(!mask.contains(PointerButton::Right));
        assert!(!mask.is_empty());
        // Raw numbers at or above 29 have no bit: untracked, never
        // colliding with another button's bit.
        mask.insert(PointerButton::Other(29));
        assert!(!mask.contains(PointerButton::Other(29)));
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

    #[test]
    fn render_stats_defaults_to_an_empty_iosurface_pool() {
        let stats = RenderStats::default();
        assert_eq!(stats.present_mode, PresentMode::IoSurface);
        assert_eq!(stats.generation, 0);
        assert_eq!(stats.target, PhysicalSize::default());
        assert_eq!(stats.target_bytes, 0);
        assert_eq!(stats.pool_slots, 0);
        assert_eq!(stats.pool_in_flight, 0);
        assert_eq!(stats.readback_bytes, 0);
        for timing in [
            stats.update_ms,
            stats.update_ms_max,
            stats.encode_ms,
            stats.encode_ms_max,
            stats.present_ms,
            stats.present_ms_max,
            stats.slot_cycle_ms,
            stats.slot_cycle_ms_max,
        ] {
            assert_eq!(timing, 0.0);
        }
    }

    #[test]
    fn render_stats_stays_a_plain_copy_value() {
        let stats = RenderStats {
            present_mode: PresentMode::Readback,
            generation: 2,
            target: PhysicalSize::new(64, 64),
            target_bytes: 64 * 64 * 4,
            pool_slots: 3,
            pool_in_flight: 2,
            readback_bytes: 64 * 64 * 4,
            present_ms: 1.5,
            ..RenderStats::default()
        };
        let copied = stats;
        assert_eq!(copied, stats);
        assert_eq!(copied.present_mode, PresentMode::Readback);
        assert_eq!(copied.target, PhysicalSize::new(64, 64));
    }

    #[test]
    fn stats_json_reports_a_stable_key_set() {
        let stats = RenderStats {
            submitted: 7,
            generation: 2,
            target: PhysicalSize::new(64, 32),
            ..RenderStats::default()
        };
        let payload = stats_json(stats);
        let object = payload.as_object().expect("stats are a JSON object");
        let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "coalesced",
                "displayed",
                "effectiveRate",
                "encodeMs",
                "encodeMsMax",
                "generation",
                "poolInFlight",
                "poolSlots",
                "presentMode",
                "presentMs",
                "presentMsMax",
                "readbackBytes",
                "rendered",
                "skippedBusy",
                "skippedCapped",
                "skippedInvisible",
                "slotCycleMs",
                "slotCycleMsMax",
                "submitted",
                "targetBytes",
                "targetHeight",
                "targetWidth",
                "tickInterval",
                "tickTimestamp",
                "ticks",
                "updateMs",
                "updateMsMax",
            ]
        );
        assert_eq!(payload["submitted"], 7);
        assert_eq!(payload["generation"], 2);
        assert_eq!(payload["targetWidth"], 64);
        assert_eq!(payload["targetHeight"], 32);
    }

    #[test]
    fn stats_json_maps_the_present_mode() {
        let payload = |mode| {
            let stats = RenderStats {
                present_mode: mode,
                ..RenderStats::default()
            };
            stats_json(stats)["presentMode"].clone()
        };
        assert_eq!(payload(PresentMode::IoSurface), "iosurface");
        assert_eq!(payload(PresentMode::SharedTexture), "sharedTexture");
        assert_eq!(payload(PresentMode::DmaBuf), "dmaBuf");
        assert_eq!(payload(PresentMode::Readback), "readback");
    }
}
