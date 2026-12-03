//! Pure AppKit-to-input-model mappings, kept free of any view or window
//! so they are unit-testable headless.

use nsh_platform_macos::objc2_app_kit::{NSEventModifierFlags, NSEventPhase};
use nsh_render_core::{GesturePhase, Key, Modifiers, PointerButton};

/// AppKit's modifier flags → [`Modifiers`], reduced to the
/// device-independent bits so per-device flags never leak through.
pub(crate) fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
    let flags = flags & NSEventModifierFlags::DeviceIndependentFlagsMask;
    Modifiers {
        shift: flags.contains(NSEventModifierFlags::Shift),
        control: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        meta: flags.contains(NSEventModifierFlags::Command),
    }
}

/// AppKit's `buttonNumber` → [`PointerButton`]: 0 is the left button, 1
/// the right, 2 the middle, anything else a numbered extra button.
pub(crate) fn pointer_button(button_number: isize) -> PointerButton {
    match button_number {
        0 => PointerButton::Left,
        1 => PointerButton::Right,
        2 => PointerButton::Middle,
        // A negative number is out of contract; clamp rather than wrap.
        n => PointerButton::Other(n.clamp(3, u16::MAX as isize) as u16),
    }
}

/// Converts an AppKit selection location — UTF-16 code units from the
/// start of `text` — to the scalar-value count the input contract's
/// preedit cursor uses. A location past the end clamps to the text's
/// length.
pub(crate) fn char_index(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    let mut characters = 0;
    for character in text.chars() {
        if units >= utf16 {
            break;
        }
        units += character.len_utf16();
        characters += 1;
    }
    characters
}

/// An AppKit event phase → the gesture phase, or `None` for the phases
/// that produce no input (`None`, `Stationary`, `MayBegin`).
pub(crate) fn gesture_phase(phase: NSEventPhase) -> Option<GesturePhase> {
    if phase.contains(NSEventPhase::Began) {
        Some(GesturePhase::Begin)
    } else if phase.contains(NSEventPhase::Changed) {
        Some(GesturePhase::Change)
    } else if phase.intersects(NSEventPhase::Ended | NSEventPhase::Cancelled) {
        Some(GesturePhase::End)
    } else {
        None
    }
}

/// The modifier a `flagsChanged` event reports, by its key code, or
/// `None` for any other key (Caps Lock, Fn, ...). Both the left and the
/// right variant of a modifier map to the same portable key.
pub(crate) fn modifier_key(key_code: u16) -> Option<Key> {
    match key_code {
        0x38 | 0x3C => Some(Key::Shift),   // kVK_Shift, kVK_RightShift
        0x3B | 0x3E => Some(Key::Control), // kVK_Control, kVK_RightControl
        0x3A | 0x3D => Some(Key::Alt),     // kVK_Option, kVK_RightOption
        0x37 | 0x36 => Some(Key::Meta),    // kVK_Command, kVK_RightCommand
        _ => None,
    }
}

/// An AppKit virtual key code → the portable key.
///
/// The codes are the ANSI virtual key codes of `HIToolbox/Events.h`
/// (`kVK_*`), stable across keyboard layouts: they identify the key's
/// position, not the character it produces. Codes outside the portable
/// keymap come through as [`Key::Other`] with the raw code.
pub(crate) fn key(key_code: u16) -> Key {
    match key_code {
        0x00 => Key::A,         // kVK_ANSI_A
        0x01 => Key::S,         // kVK_ANSI_S
        0x02 => Key::D,         // kVK_ANSI_D
        0x03 => Key::F,         // kVK_ANSI_F
        0x04 => Key::H,         // kVK_ANSI_H
        0x05 => Key::G,         // kVK_ANSI_G
        0x06 => Key::Z,         // kVK_ANSI_Z
        0x07 => Key::X,         // kVK_ANSI_X
        0x08 => Key::C,         // kVK_ANSI_C
        0x09 => Key::V,         // kVK_ANSI_V
        0x0B => Key::B,         // kVK_ANSI_B
        0x0C => Key::Q,         // kVK_ANSI_Q
        0x0D => Key::W,         // kVK_ANSI_W
        0x0E => Key::E,         // kVK_ANSI_E
        0x0F => Key::R,         // kVK_ANSI_R
        0x10 => Key::Y,         // kVK_ANSI_Y
        0x11 => Key::T,         // kVK_ANSI_T
        0x12 => Key::Digit1,    // kVK_ANSI_1
        0x13 => Key::Digit2,    // kVK_ANSI_2
        0x14 => Key::Digit3,    // kVK_ANSI_3
        0x15 => Key::Digit4,    // kVK_ANSI_4
        0x16 => Key::Digit6,    // kVK_ANSI_6
        0x17 => Key::Digit5,    // kVK_ANSI_5
        0x19 => Key::Digit9,    // kVK_ANSI_9
        0x1A => Key::Digit7,    // kVK_ANSI_7
        0x1C => Key::Digit8,    // kVK_ANSI_8
        0x1D => Key::Digit0,    // kVK_ANSI_0
        0x1F => Key::O,         // kVK_ANSI_O
        0x20 => Key::U,         // kVK_ANSI_U
        0x22 => Key::I,         // kVK_ANSI_I
        0x23 => Key::P,         // kVK_ANSI_P
        0x24 => Key::Return,    // kVK_Return
        0x25 => Key::L,         // kVK_ANSI_L
        0x26 => Key::J,         // kVK_ANSI_J
        0x28 => Key::K,         // kVK_ANSI_K
        0x2D => Key::N,         // kVK_ANSI_N
        0x2E => Key::M,         // kVK_ANSI_M
        0x30 => Key::Tab,       // kVK_Tab
        0x31 => Key::Space,     // kVK_Space
        0x33 => Key::Backspace, // kVK_Delete
        0x35 => Key::Escape,    // kVK_Escape
        0x36 => Key::Meta,      // kVK_RightCommand
        0x37 => Key::Meta,      // kVK_Command
        0x38 => Key::Shift,     // kVK_Shift
        0x3A => Key::Alt,       // kVK_Option
        0x3B => Key::Control,   // kVK_Control
        0x3C => Key::Shift,     // kVK_RightShift
        0x3D => Key::Alt,       // kVK_RightOption
        0x3E => Key::Control,   // kVK_RightControl
        0x60 => Key::F5,        // kVK_F5
        0x61 => Key::F6,        // kVK_F6
        0x62 => Key::F7,        // kVK_F7
        0x63 => Key::F3,        // kVK_F3
        0x64 => Key::F8,        // kVK_F8
        0x65 => Key::F9,        // kVK_F9
        0x67 => Key::F11,       // kVK_F11
        0x6D => Key::F10,       // kVK_F10
        0x6F => Key::F12,       // kVK_F12
        0x73 => Key::Home,      // kVK_Home
        0x74 => Key::PageUp,    // kVK_PageUp
        0x75 => Key::Delete,    // kVK_ForwardDelete
        0x76 => Key::F4,        // kVK_F4
        0x77 => Key::End,       // kVK_End
        0x78 => Key::F2,        // kVK_F2
        0x79 => Key::PageDown,  // kVK_PageDown
        0x7A => Key::F1,        // kVK_F1
        0x7B => Key::Left,      // kVK_LeftArrow
        0x7C => Key::Right,     // kVK_RightArrow
        0x7D => Key::Down,      // kVK_DownArrow
        0x7E => Key::Up,        // kVK_UpArrow
        code => Key::Other(u32::from(code)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_flags_keep_only_the_device_independent_bits() {
        let flags = NSEventModifierFlags(
            NSEventModifierFlags::Shift.0
                | NSEventModifierFlags::Command.0
                | NSEventModifierFlags::CapsLock.0
                | 0x01, // a device-dependent bit
        );
        let mapped = modifiers(flags);
        assert!(mapped.shift);
        assert!(!mapped.control);
        assert!(!mapped.alt);
        assert!(mapped.meta);
    }

    #[test]
    fn empty_modifier_flags_are_empty() {
        assert_eq!(modifiers(NSEventModifierFlags(0)), Modifiers::default());
        assert!(modifiers(NSEventModifierFlags(0)).is_empty());
    }

    #[test]
    fn button_numbers_map_to_named_and_numbered_buttons() {
        assert_eq!(pointer_button(0), PointerButton::Left);
        assert_eq!(pointer_button(1), PointerButton::Right);
        assert_eq!(pointer_button(2), PointerButton::Middle);
        assert_eq!(pointer_button(3), PointerButton::Other(3));
        assert_eq!(pointer_button(8), PointerButton::Other(8));
    }

    #[test]
    fn event_phases_map_to_gesture_phases() {
        assert_eq!(
            gesture_phase(NSEventPhase::Began),
            Some(GesturePhase::Begin)
        );
        assert_eq!(
            gesture_phase(NSEventPhase::Changed),
            Some(GesturePhase::Change)
        );
        assert_eq!(gesture_phase(NSEventPhase::Ended), Some(GesturePhase::End));
        assert_eq!(
            gesture_phase(NSEventPhase::Cancelled),
            Some(GesturePhase::End)
        );
        assert_eq!(gesture_phase(NSEventPhase::None), None);
        assert_eq!(gesture_phase(NSEventPhase::Stationary), None);
        assert_eq!(gesture_phase(NSEventPhase::MayBegin), None);
    }

    #[test]
    fn a_utf16_location_becomes_a_scalar_value_index() {
        assert_eq!(char_index("abc", 0), 0);
        assert_eq!(char_index("abc", 2), 2);
        assert_eq!(char_index("abc", 99), 3, "past the end clamps");
        // An emoji is two UTF-16 units, one scalar value.
        assert_eq!(char_index("a😀b", 1), 1);
        assert_eq!(char_index("a😀b", 3), 2);
        assert_eq!(char_index("", 4), 0);
    }

    #[test]
    fn modifier_key_codes_map_left_and_right_variants() {
        assert_eq!(modifier_key(0x38), Some(Key::Shift));
        assert_eq!(modifier_key(0x3C), Some(Key::Shift));
        assert_eq!(modifier_key(0x3B), Some(Key::Control));
        assert_eq!(modifier_key(0x3E), Some(Key::Control));
        assert_eq!(modifier_key(0x3A), Some(Key::Alt));
        assert_eq!(modifier_key(0x3D), Some(Key::Alt));
        assert_eq!(modifier_key(0x37), Some(Key::Meta));
        assert_eq!(modifier_key(0x36), Some(Key::Meta));
        assert_eq!(modifier_key(0x39), None); // kVK_CapsLock
        assert_eq!(modifier_key(0x31), None); // kVK_Space
    }

    #[test]
    fn ansi_key_codes_map_to_the_portable_keymap() {
        assert_eq!(key(0x00), Key::A);
        assert_eq!(key(0x06), Key::Z);
        assert_eq!(key(0x0D), Key::W);
        assert_eq!(key(0x2E), Key::M);
        assert_eq!(key(0x1D), Key::Digit0);
        assert_eq!(key(0x12), Key::Digit1);
        assert_eq!(key(0x7A), Key::F1);
        assert_eq!(key(0x6F), Key::F12);
        assert_eq!(key(0x35), Key::Escape);
        assert_eq!(key(0x24), Key::Return);
        assert_eq!(key(0x30), Key::Tab);
        assert_eq!(key(0x31), Key::Space);
        // kVK_Delete is the backward delete; kVK_ForwardDelete the
        // forward one.
        assert_eq!(key(0x33), Key::Backspace);
        assert_eq!(key(0x75), Key::Delete);
        assert_eq!(key(0x7B), Key::Left);
        assert_eq!(key(0x7C), Key::Right);
        assert_eq!(key(0x7D), Key::Down);
        assert_eq!(key(0x7E), Key::Up);
        assert_eq!(key(0x73), Key::Home);
        assert_eq!(key(0x77), Key::End);
        assert_eq!(key(0x74), Key::PageUp);
        assert_eq!(key(0x79), Key::PageDown);
        // Outside the portable keymap: the raw code survives.
        assert_eq!(key(0x32), Key::Other(0x32)); // kVK_ANSI_Grave
        assert_eq!(key(0x7F), Key::Other(0x7F));
    }
}
