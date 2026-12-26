//! Pure UIKit-to-input-model mappings and the touch pointer table.
//!
//! Everything here is free of UIKit objects so the mapping and pointer-id
//! rules are unit-testable on any host: the iOS view passes plain integers
//! (`UIKeyboardHIDUsage.rawValue`, `UIKeyModifierFlags.rawValue`,
//! `UIGestureRecognizerState.rawValue`), raw `UITouch` object addresses,
//! and the touch metrics. The constants below mirror UIKit's headers; they
//! are not imported from `objc2-ui-kit` because this module also compiles
//! for `cargo test` on targets where the UIKit bindings do not exist.

use nsh_render_core::{
    ButtonMask, GesturePhase, Key, Modifiers, PointerButton, PointerDevice, PointerId,
};

/// `UIGestureRecognizerState` raw values (UIKit `UIGestureRecognizer.h`).
const GESTURE_BEGAN: isize = 1;
const GESTURE_CHANGED: isize = 2;
const GESTURE_ENDED: isize = 3;
const GESTURE_CANCELLED: isize = 4;
const GESTURE_FAILED: isize = 5;

/// `UIKeyModifierFlags` raw bits (UIKit `UICommand.h`).
const FLAG_SHIFT: usize = 1 << 17;
const FLAG_CONTROL: usize = 1 << 18;
const FLAG_ALTERNATE: usize = 1 << 19;
const FLAG_COMMAND: usize = 1 << 20;

/// The largest number of simultaneous touches `PointerTracker` keeps. UIKit
/// reports at most eleven contacts on a touch screen; the cap keeps a
/// pathological stream that never delivers an end from growing without
/// bound.
pub(crate) const MAX_TRACKED_POINTERS: usize = 32;

/// A keyboard modifier transition's portable bit mask.
///
/// `UIKeyModifierFlags` is `isize` (`NSInteger`); the caller widens it to
/// `usize`. AlphaShift and NumericPad are device state, not chords, and are
/// dropped so they never leak into the portable modifiers.
pub(crate) fn map_modifiers(bits: usize) -> Modifiers {
    Modifiers {
        shift: bits & FLAG_SHIFT != 0,
        control: bits & FLAG_CONTROL != 0,
        alt: bits & FLAG_ALTERNATE != 0,
        meta: bits & FLAG_COMMAND != 0,
    }
}

/// A `UIGestureRecognizerState` raw value → the gesture phase, or `None`
/// for the states that produce no input (`Possible` and unknown values).
///
/// `Failed` is terminal like `Cancelled`: a recognizer that can no longer
/// continue has no ongoing gesture, so it ends one.
pub(crate) fn map_gesture_phase(state: isize) -> Option<GesturePhase> {
    match state {
        GESTURE_BEGAN => Some(GesturePhase::Begin),
        GESTURE_CHANGED => Some(GesturePhase::Change),
        GESTURE_ENDED | GESTURE_CANCELLED | GESTURE_FAILED => Some(GesturePhase::End),
        _ => None,
    }
}

/// A `UIKeyboardHIDUsage` raw value → the portable key.
///
/// USB HID usage codes identify a key's place on the US layout, matching
/// `nsh`'s own hardware-keyboard conventions: main-row letters, digits and
/// their function keys, navigation keys, and the modifier keys. The
/// keypad's digits and Enter map to the same portable keys as the main
/// block; punctuation and keys outside the portable keymap come through as
/// [`Key::Other`] with the raw usage so a consumer still sees the physical
/// key. A negative or out-of-range code clamps to `0` in `Other`.
pub(crate) fn map_hid_usage(usage: isize) -> Key {
    match usage {
        0x04 => Key::A,
        0x05 => Key::B,
        0x06 => Key::C,
        0x07 => Key::D,
        0x08 => Key::E,
        0x09 => Key::F,
        0x0A => Key::G,
        0x0B => Key::H,
        0x0C => Key::I,
        0x0D => Key::J,
        0x0E => Key::K,
        0x0F => Key::L,
        0x10 => Key::M,
        0x11 => Key::N,
        0x12 => Key::O,
        0x13 => Key::P,
        0x14 => Key::Q,
        0x15 => Key::R,
        0x16 => Key::S,
        0x17 => Key::T,
        0x18 => Key::U,
        0x19 => Key::V,
        0x1A => Key::W,
        0x1B => Key::X,
        0x1C => Key::Y,
        0x1D => Key::Z,
        0x1E => Key::Digit1,
        0x1F => Key::Digit2,
        0x20 => Key::Digit3,
        0x21 => Key::Digit4,
        0x22 => Key::Digit5,
        0x23 => Key::Digit6,
        0x24 => Key::Digit7,
        0x25 => Key::Digit8,
        0x26 => Key::Digit9,
        0x27 => Key::Digit0,
        0x28 | 0x58 => Key::Return,
        0x29 => Key::Escape,
        0x2A => Key::Backspace,
        0x2B => Key::Tab,
        0x2C => Key::Space,
        0x3A => Key::F1,
        0x3B => Key::F2,
        0x3C => Key::F3,
        0x3D => Key::F4,
        0x3E => Key::F5,
        0x3F => Key::F6,
        0x40 => Key::F7,
        0x41 => Key::F8,
        0x42 => Key::F9,
        0x43 => Key::F10,
        0x44 => Key::F11,
        0x45 => Key::F12,
        0x4A => Key::Home,
        0x4B => Key::PageUp,
        0x4C => Key::Delete,
        0x4D => Key::End,
        0x4E => Key::PageDown,
        0x4F => Key::Right,
        0x50 => Key::Left,
        0x51 => Key::Down,
        0x52 => Key::Up,
        // Keypad digits and Enter: the same portable keys as the main block.
        0x59 => Key::Digit1,
        0x5A => Key::Digit2,
        0x5B => Key::Digit3,
        0x5C => Key::Digit4,
        0x5D => Key::Digit5,
        0x5E => Key::Digit6,
        0x5F => Key::Digit7,
        0x60 => Key::Digit8,
        0x61 => Key::Digit9,
        0x62 => Key::Digit0,
        // The modifier keys, left and right.
        0xE0 | 0xE4 => Key::Control,
        0xE1 | 0xE5 => Key::Shift,
        0xE2 | 0xE6 => Key::Alt,
        0xE3 | 0xE7 => Key::Meta,
        other => Key::Other(u32::try_from(other).unwrap_or(0)),
    }
}

/// The portable key a `UIKey.characters()` string names, when HID usage did
/// not identify one.
///
/// A hardware keyboard normally reports a positional HID usage; a virtual
/// keyboard or an unusual input path may report only characters. A single
/// ASCII letter (either case), digit or space maps to its portable key;
/// anything else (punctuation, control characters, multi-scalar text)
/// returns `None`, and the caller keeps the raw usage.
pub(crate) fn map_characters(characters: &str) -> Option<Key> {
    let mut chars = characters.chars();
    let character = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    match character {
        'a'..='z' => Some(match character {
            'a' => Key::A,
            'b' => Key::B,
            'c' => Key::C,
            'd' => Key::D,
            'e' => Key::E,
            'f' => Key::F,
            'g' => Key::G,
            'h' => Key::H,
            'i' => Key::I,
            'j' => Key::J,
            'k' => Key::K,
            'l' => Key::L,
            'm' => Key::M,
            'n' => Key::N,
            'o' => Key::O,
            'p' => Key::P,
            'q' => Key::Q,
            'r' => Key::R,
            's' => Key::S,
            't' => Key::T,
            'u' => Key::U,
            'v' => Key::V,
            'w' => Key::W,
            'x' => Key::X,
            'y' => Key::Y,
            _ => Key::Z,
        }),
        'A'..='Z' => map_characters(&character.to_ascii_lowercase().to_string()),
        '1'..='9' => Some(match character {
            '1' => Key::Digit1,
            '2' => Key::Digit2,
            '3' => Key::Digit3,
            '4' => Key::Digit4,
            '5' => Key::Digit5,
            '6' => Key::Digit6,
            '7' => Key::Digit7,
            '8' => Key::Digit8,
            _ => Key::Digit9,
        }),
        '0' => Some(Key::Digit0),
        ' ' => Some(Key::Space),
        _ => None,
    }
}

/// A touch's normalized pressure in `0.0..=1.0` when the device reports a
/// maximum force, else `None`.
///
/// A capped or negative force clamps instead of overflowing; a non-finite
/// input or a missing maximum reports no pressure rather than `NaN`.
pub(crate) fn normalize_pressure(force: f64, max_force: f64) -> Option<f32> {
    if !force.is_finite() || !max_force.is_finite() || max_force <= 0.0 {
        return None;
    }
    Some((force / max_force).clamp(0.0, 1.0) as f32)
}

/// An Apple Pencil's normalized W3C `tiltX` / `tiltY` in `-1.0..=1.0` from
/// UIKit's `altitudeAngle` (radians above the surface, `0.0..=π/2`) and
/// `azimuthAngleInView` (radians clockwise from the right in a y-down view).
///
/// The DOM's tilt is the lean from the surface normal toward an axis:
/// upright gives `[0, 0]`, a 45° lean toward +X gives `[0.5, 0]`, toward +Y
/// (down) `[0, 0.5]`, and a flat stylus gives full tilt `1.0` along its
/// azimuth. `atan2` avoids dividing by `tan(altitude)`, so the flat reading
/// is continuous instead of collapsing to zero. Non-finite inputs and a
/// negative altitude map to `[0, 0]`.
pub(crate) fn pencil_tilt(altitude_rad: f64, azimuth_rad: f64) -> [f32; 2] {
    if !altitude_rad.is_finite() || !azimuth_rad.is_finite() || altitude_rad < 0.0 {
        return [0.0, 0.0];
    }
    let altitude = altitude_rad.clamp(0.0, std::f64::consts::FRAC_PI_2);
    let cos_alt = altitude.cos();
    let sin_alt = altitude.sin();
    let tilt_x = (cos_alt * azimuth_rad.cos()).atan2(sin_alt) / std::f64::consts::FRAC_PI_2;
    let tilt_y = (cos_alt * azimuth_rad.sin()).atan2(sin_alt) / std::f64::consts::FRAC_PI_2;
    [
        (tilt_x as f32).clamp(-1.0, 1.0),
        (tilt_y as f32).clamp(-1.0, 1.0),
    ]
}

/// A UIKit mouse button index (bit `n` of `UIEventButtonMask`) to the
/// portable button.
pub(crate) fn pointer_button(button: u32) -> PointerButton {
    match button {
        0 => PointerButton::Left,
        1 => PointerButton::Right,
        2 => PointerButton::Middle,
        other => PointerButton::Other(u16::try_from(other).unwrap_or(u16::MAX)),
    }
}

/// A raw `UIEventButtonMask` bit set to the portable held-button set.
pub(crate) fn button_mask_from_bits(bits: usize) -> ButtonMask {
    let mut mask = ButtonMask::NONE;
    let mut remaining = bits;
    while remaining != 0 {
        let index = remaining.trailing_zeros();
        mask.insert(pointer_button(index));
        remaining &= remaining - 1;
    }
    mask
}

/// The lowest button set in a raw `UIEventButtonMask`, if any.
pub(crate) fn first_button_from_bits(bits: usize) -> Option<PointerButton> {
    (bits != 0).then(|| pointer_button(bits.trailing_zeros()))
}

/// One tracked contact's stable identity and last position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ActivePointer {
    /// The pointer id reported to the source.
    pub(crate) id: PointerId,
    /// The last logical position of the contact.
    pub(crate) position: [f32; 2],
    /// The device class of the contact.
    pub(crate) device: PointerDevice,
}

/// One touch transition's identity and previous sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct TouchSample {
    /// The contact's stable pointer id.
    pub(crate) id: PointerId,
    /// The previous position, when the contact was already tracked.
    pub(crate) previous: Option<[f32; 2]>,
}

/// The view's active touch table: maps each `UITouch` object address to a
/// stable, unique [`PointerId`].
///
/// A contact keeps its id from `Began` through `Ended`/`Cancelled`, so
/// simultaneous fingers never share an id. Ids start at 1 (0 is the mouse)
/// and are never reused while active, even across wraparound. The table is
/// bounded by [`MAX_TRACKED_POINTERS`]: if a new contact arrives while full,
/// the oldest entry is dropped, so a lifecycle change that lost an end can
/// never grow the state without bound.
#[derive(Debug)]
pub(crate) struct PointerTracker {
    active: Vec<Entry>,
    next_id: u32,
}

impl Default for PointerTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PointerTracker {
    /// An empty tracker with the first touch id.
    pub(crate) fn new() -> Self {
        Self {
            active: Vec::new(),
            next_id: 1,
        }
    }

    /// Registers `touch` at `position` or updates its entry, returning its
    /// stable id and the position it had before this sample.
    pub(crate) fn track(
        &mut self,
        touch: usize,
        position: [f32; 2],
        device: PointerDevice,
    ) -> TouchSample {
        if let Some(entry) = self.active.iter_mut().find(|entry| entry.touch == touch) {
            let previous = std::mem::replace(&mut entry.pointer.position, position);
            entry.pointer.device = device;
            return TouchSample {
                id: entry.pointer.id,
                previous: Some(previous),
            };
        }
        if self.len() >= MAX_TRACKED_POINTERS {
            self.active.remove(0);
        }
        let id = self.allocate();
        self.active.push(Entry {
            touch,
            pointer: ActivePointer {
                id,
                position,
                device,
            },
        });
        TouchSample { id, previous: None }
    }

    /// Updates a contact the tracker already knows. An unknown contact
    /// yields `None` instead of inventing a move for a press never seen.
    pub(crate) fn update(&mut self, touch: usize, position: [f32; 2]) -> Option<TouchSample> {
        let entry = self.active.iter_mut().find(|entry| entry.touch == touch)?;
        let previous = std::mem::replace(&mut entry.pointer.position, position);
        Some(TouchSample {
            id: entry.pointer.id,
            previous: Some(previous),
        })
    }

    /// Removes and returns a contact's identity, or `None` for a contact
    /// this tracker never saw.
    pub(crate) fn release(&mut self, touch: usize) -> Option<ActivePointer> {
        let pointer = self.lookup(touch)?;
        self.active.retain(|entry| entry.touch != touch);
        Some(pointer)
    }

    /// The active pointer for `touch`, without changing the table.
    pub(crate) fn lookup(&self, touch: usize) -> Option<ActivePointer> {
        self.active
            .iter()
            .find(|entry| entry.touch == touch)
            .map(|entry| entry.pointer)
    }

    /// Empties the table, returning every active pointer so the view can
    /// cancel them; pointer ids keep climbing afterwards.
    pub(crate) fn clear(&mut self) -> Vec<ActivePointer> {
        self.active.drain(..).map(|entry| entry.pointer).collect()
    }

    /// How many contacts are currently tracked.
    pub(crate) fn len(&self) -> usize {
        self.active.len()
    }

    /// Allocates the next id not held by an active contact.
    fn allocate(&mut self) -> PointerId {
        loop {
            let candidate = self.next_id;
            self.next_id = self.next_id.wrapping_add(1);
            if candidate != 0
                && !self
                    .active
                    .iter()
                    .any(|entry| entry.pointer.id == PointerId(candidate))
            {
                return PointerId(candidate);
            }
        }
    }
}

/// One entry of the active table: the UIKit object address and its pointer.
#[derive(Debug)]
struct Entry {
    touch: usize,
    pointer: ActivePointer,
}

#[cfg(test)]
mod tests {
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};

    use super::*;

    #[test]
    fn modifier_bits_keep_only_the_chord_modifiers() {
        let mapped = map_modifiers(FLAG_SHIFT | FLAG_ALTERNATE | (1 << 16) | (1 << 21));
        assert!(mapped.shift);
        assert!(!mapped.control);
        assert!(mapped.alt);
        assert!(!mapped.meta);
        assert_eq!(map_modifiers(0), Modifiers::default());
        assert!(map_modifiers(0).is_empty());
        assert_eq!(
            map_modifiers(FLAG_SHIFT | FLAG_CONTROL | FLAG_ALTERNATE | FLAG_COMMAND),
            Modifiers {
                shift: true,
                control: true,
                alt: true,
                meta: true,
            }
        );
    }

    #[test]
    fn gesture_states_map_to_phases() {
        assert_eq!(map_gesture_phase(GESTURE_BEGAN), Some(GesturePhase::Begin));
        assert_eq!(
            map_gesture_phase(GESTURE_CHANGED),
            Some(GesturePhase::Change)
        );
        assert_eq!(map_gesture_phase(GESTURE_ENDED), Some(GesturePhase::End));
        assert_eq!(
            map_gesture_phase(GESTURE_CANCELLED),
            Some(GesturePhase::End)
        );
        assert_eq!(map_gesture_phase(GESTURE_FAILED), Some(GesturePhase::End));
        // Possible (0) and unknown states produce no input.
        assert_eq!(map_gesture_phase(0), None);
        assert_eq!(map_gesture_phase(99), None);
    }

    #[test]
    fn hid_usages_map_to_the_portable_keymap() {
        assert_eq!(map_hid_usage(0x04), Key::A);
        assert_eq!(map_hid_usage(0x1D), Key::Z);
        assert_eq!(map_hid_usage(0x1E), Key::Digit1);
        assert_eq!(map_hid_usage(0x26), Key::Digit9);
        assert_eq!(map_hid_usage(0x27), Key::Digit0);
        assert_eq!(map_hid_usage(0x28), Key::Return);
        assert_eq!(map_hid_usage(0x58), Key::Return);
        assert_eq!(map_hid_usage(0x29), Key::Escape);
        assert_eq!(map_hid_usage(0x2A), Key::Backspace);
        assert_eq!(map_hid_usage(0x2B), Key::Tab);
        assert_eq!(map_hid_usage(0x2C), Key::Space);
        assert_eq!(map_hid_usage(0x3A), Key::F1);
        assert_eq!(map_hid_usage(0x45), Key::F12);
        assert_eq!(map_hid_usage(0x4A), Key::Home);
        assert_eq!(map_hid_usage(0x4B), Key::PageUp);
        assert_eq!(map_hid_usage(0x4C), Key::Delete);
        assert_eq!(map_hid_usage(0x4D), Key::End);
        assert_eq!(map_hid_usage(0x4E), Key::PageDown);
        assert_eq!(map_hid_usage(0x4F), Key::Right);
        assert_eq!(map_hid_usage(0x50), Key::Left);
        assert_eq!(map_hid_usage(0x51), Key::Down);
        assert_eq!(map_hid_usage(0x52), Key::Up);
        assert_eq!(map_hid_usage(0x59), Key::Digit1);
        assert_eq!(map_hid_usage(0x62), Key::Digit0);
        assert_eq!(map_hid_usage(0xE0), Key::Control);
        assert_eq!(map_hid_usage(0xE4), Key::Control);
        assert_eq!(map_hid_usage(0xE1), Key::Shift);
        assert_eq!(map_hid_usage(0xE5), Key::Shift);
        assert_eq!(map_hid_usage(0xE2), Key::Alt);
        assert_eq!(map_hid_usage(0xE6), Key::Alt);
        assert_eq!(map_hid_usage(0xE3), Key::Meta);
        assert_eq!(map_hid_usage(0xE7), Key::Meta);
        // Punctuation and keys with no portable variant keep the raw usage.
        assert_eq!(map_hid_usage(0x2D), Key::Other(0x2D));
        assert_eq!(map_hid_usage(0x2F), Key::Other(0x2F));
        assert_eq!(map_hid_usage(0x39), Key::Other(0x39));
        assert_eq!(map_hid_usage(-1), Key::Other(0));
    }

    #[test]
    fn characters_are_a_fallback_for_unmapped_usages() {
        assert_eq!(map_characters("a"), Some(Key::A));
        assert_eq!(map_characters("Z"), Some(Key::Z));
        assert_eq!(map_characters("0"), Some(Key::Digit0));
        assert_eq!(map_characters("7"), Some(Key::Digit7));
        assert_eq!(map_characters(" "), Some(Key::Space));
        assert_eq!(map_characters("?"), None);
        assert_eq!(map_characters("ab"), None);
        assert_eq!(map_characters(""), None);
    }

    #[test]
    fn pressure_normalizes_and_clamps() {
        assert_eq!(normalize_pressure(0.5, 1.0), Some(0.5));
        assert_eq!(normalize_pressure(1.5, 1.0), Some(1.0));
        assert_eq!(normalize_pressure(-0.5, 1.0), Some(0.0));
        assert_eq!(normalize_pressure(0.5, 0.0), None);
        assert_eq!(normalize_pressure(0.5, -1.0), None);
        assert_eq!(normalize_pressure(f64::NAN, 1.0), None);
        assert_eq!(normalize_pressure(0.5, f64::INFINITY), None);
    }

    #[test]
    fn pencil_tilt_is_normalized_to_the_unit_range() {
        // Upright: no lean on either axis.
        let upright = pencil_tilt(FRAC_PI_2, 0.0);
        assert!(upright[0].abs() < 1e-4 && upright[1].abs() < 1e-4);
        // 45° above the surface toward +X: half tilt.
        let plus_x = pencil_tilt(FRAC_PI_4, 0.0);
        assert!((plus_x[0] - 0.5).abs() < 1e-4);
        assert!(plus_x[1].abs() < 1e-4);
        // 45° above the surface toward +Y (azimuth π/2 in a y-down view).
        let plus_y = pencil_tilt(FRAC_PI_4, FRAC_PI_2);
        assert!(plus_y[0].abs() < 1e-4);
        assert!((plus_y[1] - 0.5).abs() < 1e-4);
        // Opposite directions are negative.
        let minus_x = pencil_tilt(FRAC_PI_4, std::f64::consts::PI);
        assert!((minus_x[0] + 0.5).abs() < 1e-4);
        // A flat stylus along +X reaches full tilt instead of collapsing.
        assert_eq!(pencil_tilt(0.0, 0.0), [1.0, 0.0]);
        // Non-finite and negative readings map to no tilt, and the result
        // always stays inside the unit range.
        assert_eq!(pencil_tilt(f64::NAN, 0.0), [0.0, 0.0]);
        assert_eq!(pencil_tilt(FRAC_PI_4, f64::NAN), [0.0, 0.0]);
        assert_eq!(pencil_tilt(-0.1, 0.0), [0.0, 0.0]);
        assert_eq!(pencil_tilt(f64::NEG_INFINITY, 0.0), [0.0, 0.0]);
        let clamped = pencil_tilt(0.01, 0.0);
        assert!(clamped[0] <= 1.0 && clamped[0] >= -1.0);
        assert!(clamped[1] <= 1.0 && clamped[1] >= -1.0);
    }

    #[test]
    fn button_bits_map_to_the_portable_buttons() {
        assert_eq!(pointer_button(0), PointerButton::Left);
        assert_eq!(pointer_button(1), PointerButton::Right);
        assert_eq!(pointer_button(2), PointerButton::Middle);
        assert_eq!(pointer_button(3), PointerButton::Other(3));
        let mask = button_mask_from_bits(0b101);
        assert!(mask.contains(PointerButton::Left));
        assert!(mask.contains(PointerButton::Middle));
        assert!(!mask.contains(PointerButton::Right));
        assert_eq!(first_button_from_bits(0b10), Some(PointerButton::Right));
        assert_eq!(first_button_from_bits(0), None);
    }

    #[test]
    fn pointer_tracker_keeps_ids_stable_and_unique() {
        let mut tracker = PointerTracker::new();
        let first = tracker.track(0x1000, [1.0, 2.0], PointerDevice::Touch);
        assert_eq!(first.id, PointerId(1));
        assert_eq!(first.previous, None);
        let second = tracker.track(0x2000, [3.0, 4.0], PointerDevice::Touch);
        assert_eq!(second.id, PointerId(2));
        assert_eq!(tracker.len(), 2);

        // A move reports the previous position and the same id.
        let moved = tracker.update(0x1000, [5.0, 6.0]).expect("a tracked move");
        assert_eq!(moved.id, PointerId(1));
        assert_eq!(moved.previous, Some([1.0, 2.0]));
        assert_eq!(
            tracker.lookup(0x1000),
            Some(ActivePointer {
                id: PointerId(1),
                position: [5.0, 6.0],
                device: PointerDevice::Touch,
            })
        );
        // An unknown contact never invents a move.
        assert_eq!(tracker.update(0x3000, [0.0, 0.0]), None);

        // Ending one contact releases only its id; the next contact gets a
        // fresh id and never the active one.
        let ended = tracker.release(0x1000).expect("a released contact");
        assert_eq!(ended.id, PointerId(1));
        assert_eq!(tracker.release(0x1000), None);
        let third = tracker.track(0x3000, [7.0, 8.0], PointerDevice::Pen);
        assert_eq!(third.id, PointerId(3));
        assert_eq!(tracker.len(), 2);
    }

    #[test]
    fn pointer_tracker_caps_stale_entries_and_clears_on_detach() {
        let mut tracker = PointerTracker::new();
        for address in 0..(MAX_TRACKED_POINTERS + 4) {
            tracker.track(address, [address as f32, 0.0], PointerDevice::Touch);
        }
        assert_eq!(tracker.len(), MAX_TRACKED_POINTERS);
        // The oldest entries were evicted; the newest survive with unique ids.
        assert_eq!(tracker.lookup(0), None);
        assert_eq!(tracker.lookup(3), None);
        assert_eq!(tracker.lookup(4).map(|entry| entry.id), Some(PointerId(5)));
        let last = MAX_TRACKED_POINTERS + 3;
        assert_eq!(
            tracker.lookup(last).map(|entry| entry.id),
            Some(PointerId((last + 1) as u32))
        );

        let cleared = tracker.clear();
        assert_eq!(cleared.len(), MAX_TRACKED_POINTERS);
        assert_eq!(tracker.len(), 0);
        assert!(tracker.clear().is_empty());
        // Ids keep climbing after a clear, so a stale cancel cannot match a
        // new contact's id.
        let next = tracker.track(99, [0.0, 0.0], PointerDevice::Touch);
        assert_eq!(next.id, PointerId((MAX_TRACKED_POINTERS + 5) as u32));
    }

    #[test]
    fn clearing_preserves_each_pointer_device() {
        let mut tracker = PointerTracker::new();
        tracker.track(1, [1.0, 1.0], PointerDevice::Pen);
        tracker.track(2, [2.0, 2.0], PointerDevice::Touch);
        let cleared = tracker.clear();
        assert_eq!(cleared.len(), 2);
        assert_eq!(cleared[0].device, PointerDevice::Pen);
        assert_eq!(cleared[1].device, PointerDevice::Touch);
        assert_eq!(cleared[0].position, [1.0, 1.0]);
    }
}
