//! Device-neutral input routed to a render view.

/// Native input routed to a render view without a JavaScript round trip.
///
/// All positions and deltas are logical points from the view's top left.
/// A receiver that needs physical texels (a picking readback, say)
/// multiplies by `WgpuContext::scale_factor`.
#[derive(Debug, Clone, PartialEq)]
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
    /// A key transition. This carries the portable keymap only; the text a
    /// key composes, and an input method's composition, arrive as [`Text`].
    ///
    /// [`Text`]: RenderInput::Text
    Key {
        /// The key's phase.
        phase: KeyPhase,
        /// The key, by its portable identity or raw platform code.
        key: Key,
        /// The modifiers held at the time of the transition.
        modifiers: Modifiers,
    },
    /// Text or an input method's composition changed.
    ///
    /// A host emits a `Commit` once per accepted string, a `Preedit` for
    /// every update of an unfinished composition, and a `Cancel` when the
    /// composition is abandoned. The phases never coalesce: each is an
    /// event in the order the user produced it.
    Text {
        /// The text of this phase: the committed string, the current
        /// preedit, or the composition being cancelled.
        text: String,
        /// What the text is.
        composition: TextPhase,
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

    /// Removes `button` from the set.
    pub fn remove(&mut self, button: PointerButton) {
        if let Some(bit) = Self::bit(button) {
            self.0 &= !bit;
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

/// What an input method's text is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TextPhase {
    /// The text was committed: the application accepts it once.
    Commit,
    /// An unfinished composition, replaced by the next `Preedit` or ended
    /// by a `Commit` or a `Cancel`. `cursor` is the composition cursor as a
    /// count of Unicode scalar values from the start of `text` when the
    /// platform reports one.
    Preedit {
        /// The cursor position inside `text`, in scalar values.
        cursor: Option<usize>,
    },
    /// The composition was abandoned; `text` is the discarded preedit, or
    /// empty when the platform does not report it.
    Cancel,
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

#[cfg(test)]
mod tests;
