//! The portable keymap and the non-pointer input commands.
//!
//! The Windows and web hosts receive keyboard, text, focus and pinch input
//! through the same ordered command channel as pointer input. This module
//! owns the mapping from the wire names the TypeScript side sends to the
//! contract's [`Key`], [`Modifiers`] and [`RenderInput`] values, so both
//! hosts share one truth.
//!
//! A key name is a DOM `KeyboardEvent.code` (`"KeyA"`, `"ArrowLeft"`,
//! `"ShiftLeft"`), a Win32 virtual-key name (`"VK_LEFT"`), a portable name
//! (`"a"`, `"escape"`, `"f5"`) or an explicit raw code (`"Other(42)"`).
//! Unknown names are rejected rather than guessed: a wrong key is worse
//! than a dropped one.

use std::sync::atomic::{AtomicBool, Ordering};

use nsh_render_core::{GesturePhase, Key, KeyPhase, Modifiers, RenderInput, TextPhase};
use serde_json::Value as JsonValue;

/// The `phase` values of the `key` command.
pub mod phase {
    /// The key was pressed.
    pub const DOWN: &str = "down";
    /// The key repeated while held.
    pub const REPEAT: &str = "repeat";
    /// The key was released.
    pub const UP: &str = "up";
}

/// The `composition` values of the `text` command.
pub mod composition {
    /// The text was committed.
    pub const COMMIT: &str = "commit";
    /// An unfinished input-method composition.
    pub const PREEDIT: &str = "preedit";
    /// The composition was abandoned.
    pub const CANCEL: &str = "cancel";
}

static UNKNOWN_KEY_WARNED: AtomicBool = AtomicBool::new(false);
static MALFORMED_WARNED: AtomicBool = AtomicBool::new(false);

/// Whether `name` is one of the non-pointer input commands this module
/// interprets. A host consumes these instead of forwarding them to the
/// application as business commands.
pub fn handles(name: &str) -> bool {
    matches!(name, "key" | "text" | "focus" | "pinch")
}

/// Converts one non-pointer input command into the view's input, or
/// `None` when the command is unknown or malformed.
pub fn update(name: &str, args: &JsonValue) -> Option<RenderInput> {
    match name {
        "key" => key_update(args),
        "text" => text_update(args),
        "focus" => Some(RenderInput::Focus {
            focused: args
                .get("focused")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
        }),
        "pinch" => pinch_update(args),
        _ => None,
    }
}

fn key_update(args: &JsonValue) -> Option<RenderInput> {
    let name = args.get("key").and_then(JsonValue::as_str)?;
    let Some(key) = key(name) else {
        if !UNKNOWN_KEY_WARNED.swap(true, Ordering::Relaxed) {
            log::warn!("ignoring an unknown key {name:?}");
        }
        return None;
    };
    let phase = match args.get("phase").and_then(JsonValue::as_str) {
        Some(phase::DOWN) | None => KeyPhase::Down,
        Some(phase::REPEAT) => KeyPhase::Repeat,
        Some(phase::UP) => KeyPhase::Up,
        Some(other) => {
            if !MALFORMED_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring a key command with unknown phase {other:?}");
            }
            return None;
        }
    };
    Some(RenderInput::Key {
        phase,
        key,
        modifiers: modifiers(args.get("modifiers")),
    })
}

fn text_update(args: &JsonValue) -> Option<RenderInput> {
    let text = args
        .get("text")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    let composition = match args
        .get("composition")
        .and_then(JsonValue::as_str)
        .unwrap_or(composition::COMMIT)
    {
        composition::COMMIT | "insert" => TextPhase::Commit,
        composition::PREEDIT | "compose" | "marked" => TextPhase::Preedit {
            cursor: args
                .get("cursor")
                .and_then(JsonValue::as_u64)
                .map(|cursor| cursor as usize),
        },
        composition::CANCEL | "unmark" => TextPhase::Cancel,
        other => {
            if !MALFORMED_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring a text command with unknown composition {other:?}");
            }
            return None;
        }
    };
    Some(RenderInput::Text { text, composition })
}

fn pinch_update(args: &JsonValue) -> Option<RenderInput> {
    let phase = match args
        .get("phase")
        .and_then(JsonValue::as_str)
        .unwrap_or("change")
    {
        "begin" | "start" | "began" => GesturePhase::Begin,
        "change" | "move" | "changed" => GesturePhase::Change,
        "end" | "ended" | "cancel" | "cancelled" => GesturePhase::End,
        other => {
            if !MALFORMED_WARNED.swap(true, Ordering::Relaxed) {
                log::warn!("ignoring a pinch command with unknown phase {other:?}");
            }
            return None;
        }
    };
    let number = |name: &str| args.get(name).and_then(JsonValue::as_f64);
    Some(RenderInput::Pinch {
        phase,
        position: [
            number("x").unwrap_or(0.0) as f32,
            number("y").unwrap_or(0.0) as f32,
        ],
        magnification: number("magnification").unwrap_or(0.0) as f32,
        rotation: number("rotation").unwrap_or(0.0) as f32,
    })
}

/// The `{shift, control, alt, platform}` object a command carries, as the
/// view's modifiers. `meta`, `command` and `super` are accepted as aliases
/// of `platform`, so a host forwarding a DOM payload needs no translation.
pub fn modifiers(value: Option<&JsonValue>) -> Modifiers {
    let held = |names: &[&str]| {
        value.is_some_and(|modifiers| {
            names.iter().any(|name| {
                modifiers
                    .get(name)
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(false)
            })
        })
    };
    Modifiers {
        shift: held(&["shift"]),
        control: held(&["control", "ctrl"]),
        alt: held(&["alt", "option"]),
        meta: held(&["platform", "meta", "command", "super"]),
    }
}

/// Maps a DOM `KeyboardEvent.code`, a Win32 virtual-key name or a portable
/// key name to the portable key, or `None` when the name is outside the
/// keymap.
pub fn key(name: &str) -> Option<Key> {
    if let Some(rest) = name.strip_prefix("Key") {
        return letter(rest);
    }
    if let Some(rest) = name.strip_prefix("Digit") {
        return digit(rest);
    }
    if let Some(rest) = name.strip_prefix("Numpad") {
        return if rest == "Enter" {
            Some(Key::Return)
        } else {
            digit(rest)
        };
    }
    if let Some(rest) = name.strip_prefix("VK_") {
        return if let Some(key) = letter(rest).or_else(|| digit(rest)) {
            Some(key)
        } else {
            named(&rest.to_ascii_lowercase())
        };
    }
    if let Some(rest) = name
        .strip_prefix("Other(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return rest.parse().ok().map(Key::Other);
    }
    if name.chars().count() == 1 {
        return letter(name).or_else(|| digit(name));
    }
    named(&name.to_ascii_lowercase())
}

fn letter(name: &str) -> Option<Key> {
    let mut chars = name.chars();
    let character = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(match character.to_ascii_uppercase() {
        'A' => Key::A,
        'B' => Key::B,
        'C' => Key::C,
        'D' => Key::D,
        'E' => Key::E,
        'F' => Key::F,
        'G' => Key::G,
        'H' => Key::H,
        'I' => Key::I,
        'J' => Key::J,
        'K' => Key::K,
        'L' => Key::L,
        'M' => Key::M,
        'N' => Key::N,
        'O' => Key::O,
        'P' => Key::P,
        'Q' => Key::Q,
        'R' => Key::R,
        'S' => Key::S,
        'T' => Key::T,
        'U' => Key::U,
        'V' => Key::V,
        'W' => Key::W,
        'X' => Key::X,
        'Y' => Key::Y,
        'Z' => Key::Z,
        _ => return None,
    })
}

fn digit(name: &str) -> Option<Key> {
    match name {
        "0" => Some(Key::Digit0),
        "1" => Some(Key::Digit1),
        "2" => Some(Key::Digit2),
        "3" => Some(Key::Digit3),
        "4" => Some(Key::Digit4),
        "5" => Some(Key::Digit5),
        "6" => Some(Key::Digit6),
        "7" => Some(Key::Digit7),
        "8" => Some(Key::Digit8),
        "9" => Some(Key::Digit9),
        _ => None,
    }
}

/// The portable names: DOM named keys, Win32 names with the `VK_` prefix
/// stripped, and the lowercase spellings a portable payload may use.
fn named(name: &str) -> Option<Key> {
    match name {
        "escape" | "esc" => Some(Key::Escape),
        "enter" | "return" => Some(Key::Return),
        "tab" => Some(Key::Tab),
        "space" => Some(Key::Space),
        "delete" | "del" => Some(Key::Delete),
        "backspace" | "back" => Some(Key::Backspace),
        "arrowleft" | "left" => Some(Key::Left),
        "arrowright" | "right" => Some(Key::Right),
        "arrowup" | "up" => Some(Key::Up),
        "arrowdown" | "down" => Some(Key::Down),
        "home" => Some(Key::Home),
        "end" => Some(Key::End),
        "pageup" | "prior" => Some(Key::PageUp),
        "pagedown" | "next" => Some(Key::PageDown),
        "shift" | "shiftleft" | "shiftright" => Some(Key::Shift),
        "control" | "ctrl" | "controlleft" | "controlright" => Some(Key::Control),
        "alt" | "option" | "altleft" | "altright" | "menu" => Some(Key::Alt),
        "meta" | "command" | "cmd" | "super" | "win" | "lwin" | "rwin" | "metaleft"
        | "metaright" | "osleft" | "osright" => Some(Key::Meta),
        name => f_key(name),
    }
}

fn f_key(name: &str) -> Option<Key> {
    let number: u32 = name.strip_prefix('f')?.parse().ok()?;
    Some(match number {
        1 => Key::F1,
        2 => Key::F2,
        3 => Key::F3,
        4 => Key::F4,
        5 => Key::F5,
        6 => Key::F6,
        7 => Key::F7,
        8 => Key::F8,
        9 => Key::F9,
        10 => Key::F10,
        11 => Key::F11,
        12 => Key::F12,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn dom_codes_map_to_the_portable_keys() {
        assert_eq!(key("KeyA"), Some(Key::A));
        assert_eq!(key("KeyZ"), Some(Key::Z));
        assert_eq!(key("Digit0"), Some(Key::Digit0));
        assert_eq!(key("Digit9"), Some(Key::Digit9));
        assert_eq!(key("F1"), Some(Key::F1));
        assert_eq!(key("F12"), Some(Key::F12));
        assert_eq!(key("Escape"), Some(Key::Escape));
        assert_eq!(key("Enter"), Some(Key::Return));
        assert_eq!(key("NumpadEnter"), Some(Key::Return));
        assert_eq!(key("Tab"), Some(Key::Tab));
        assert_eq!(key("Space"), Some(Key::Space));
        assert_eq!(key("Delete"), Some(Key::Delete));
        assert_eq!(key("Backspace"), Some(Key::Backspace));
        assert_eq!(key("ArrowLeft"), Some(Key::Left));
        assert_eq!(key("ArrowRight"), Some(Key::Right));
        assert_eq!(key("ArrowUp"), Some(Key::Up));
        assert_eq!(key("ArrowDown"), Some(Key::Down));
        assert_eq!(key("Home"), Some(Key::Home));
        assert_eq!(key("End"), Some(Key::End));
        assert_eq!(key("PageUp"), Some(Key::PageUp));
        assert_eq!(key("PageDown"), Some(Key::PageDown));
        assert_eq!(key("ShiftLeft"), Some(Key::Shift));
        assert_eq!(key("ShiftRight"), Some(Key::Shift));
        assert_eq!(key("ControlLeft"), Some(Key::Control));
        assert_eq!(key("AltRight"), Some(Key::Alt));
        assert_eq!(key("MetaLeft"), Some(Key::Meta));
        assert_eq!(key("OSRight"), Some(Key::Meta));
        assert_eq!(key("Numpad7"), Some(Key::Digit7));
    }

    #[test]
    fn win32_virtual_key_names_map_too() {
        assert_eq!(key("VK_A"), Some(Key::A));
        assert_eq!(key("VK_5"), Some(Key::Digit5));
        assert_eq!(key("VK_ESCAPE"), Some(Key::Escape));
        assert_eq!(key("VK_RETURN"), Some(Key::Return));
        assert_eq!(key("VK_BACK"), Some(Key::Backspace));
        assert_eq!(key("VK_DELETE"), Some(Key::Delete));
        assert_eq!(key("VK_LEFT"), Some(Key::Left));
        assert_eq!(key("VK_PRIOR"), Some(Key::PageUp));
        assert_eq!(key("VK_NEXT"), Some(Key::PageDown));
        assert_eq!(key("VK_MENU"), Some(Key::Alt));
        assert_eq!(key("VK_LWIN"), Some(Key::Meta));
        assert_eq!(key("VK_F9"), Some(Key::F9));
    }

    #[test]
    fn portable_names_and_single_characters_map() {
        assert_eq!(key("a"), Some(Key::A));
        assert_eq!(key("A"), Some(Key::A));
        assert_eq!(key("7"), Some(Key::Digit7));
        assert_eq!(key("escape"), Some(Key::Escape));
        assert_eq!(key("Enter"), Some(Key::Return));
        assert_eq!(key("left"), Some(Key::Left));
        assert_eq!(key("f5"), Some(Key::F5));
        assert_eq!(key("cmd"), Some(Key::Meta));
        assert_eq!(key("Other(42)"), Some(Key::Other(42)));
        // Unknown names are rejected, never guessed into a nearby key.
        assert_eq!(key("Unidentified"), None);
        assert_eq!(key("F13"), None);
        assert_eq!(key("banana"), None);
        assert_eq!(key("Other(x)"), None);
    }

    #[test]
    fn key_commands_become_key_input() {
        let input = update(
            "key",
            &json!({
                "phase": "down",
                "key": "KeyA",
                "modifiers": { "shift": true, "platform": true }
            }),
        );
        assert_eq!(
            input,
            Some(RenderInput::Key {
                phase: KeyPhase::Down,
                key: Key::A,
                modifiers: Modifiers {
                    shift: true,
                    meta: true,
                    ..Modifiers::default()
                },
            })
        );
        let repeat = update("key", &json!({ "phase": "repeat", "key": "ArrowLeft" }));
        assert!(matches!(
            repeat,
            Some(RenderInput::Key {
                phase: KeyPhase::Repeat,
                key: Key::Left,
                ..
            })
        ));
        let up = update("key", &json!({ "phase": "up", "key": "Escape" }));
        assert!(matches!(
            up,
            Some(RenderInput::Key {
                phase: KeyPhase::Up,
                key: Key::Escape,
                ..
            })
        ));
        assert_eq!(
            update("key", &json!({ "phase": "down", "key": "banana" })),
            None
        );
    }

    #[test]
    fn text_commands_carry_commit_preedit_and_cancel() {
        assert_eq!(
            update("text", &json!({ "text": "hello" })),
            Some(RenderInput::Text {
                text: "hello".to_owned(),
                composition: TextPhase::Commit,
            })
        );
        assert_eq!(
            update(
                "text",
                &json!({ "text": "にほ", "composition": "preedit", "cursor": 1 }),
            ),
            Some(RenderInput::Text {
                text: "にほ".to_owned(),
                composition: TextPhase::Preedit { cursor: Some(1) },
            })
        );
        assert_eq!(
            update("text", &json!({ "text": "にほ", "composition": "cancel" }),),
            Some(RenderInput::Text {
                text: "にほ".to_owned(),
                composition: TextPhase::Cancel,
            })
        );
        assert_eq!(update("text", &json!({ "composition": "marker" })), None);
    }

    #[test]
    fn focus_and_pinch_commands_are_typed_input() {
        assert_eq!(
            update("focus", &json!({ "focused": true })),
            Some(RenderInput::Focus { focused: true })
        );
        assert_eq!(
            update("focus", &json!({})),
            Some(RenderInput::Focus { focused: false })
        );
        assert_eq!(
            update(
                "pinch",
                &json!({
                    "phase": "start",
                    "x": 10,
                    "y": 20,
                    "magnification": 0.25,
                    "rotation": -4.5
                }),
            ),
            Some(RenderInput::Pinch {
                phase: GesturePhase::Begin,
                position: [10.0, 20.0],
                magnification: 0.25,
                rotation: -4.5,
            })
        );
        assert_eq!(
            update("pinch", &json!({ "phase": "move" })),
            Some(RenderInput::Pinch {
                phase: GesturePhase::Change,
                position: [0.0, 0.0],
                magnification: 0.0,
                rotation: 0.0,
            })
        );
        assert_eq!(
            update("pinch", &json!({ "phase": "ended" })),
            Some(RenderInput::Pinch {
                phase: GesturePhase::End,
                position: [0.0, 0.0],
                magnification: 0.0,
                rotation: 0.0,
            })
        );
        assert_eq!(update("pinch", &json!({ "phase": "wiggle" })), None);
    }

    #[test]
    fn only_the_input_commands_are_claimed() {
        assert!(handles("key"));
        assert!(handles("text"));
        assert!(handles("focus"));
        assert!(handles("pinch"));
        assert!(!handles("pointer"));
        assert!(!handles("resetCamera"));
        assert_eq!(update("resetCamera", &json!({})), None);
    }

    #[test]
    fn modifiers_accept_the_host_and_dom_spellings() {
        let mapped = modifiers(Some(&json!({
            "shift": true,
            "ctrl": true,
            "option": true,
            "command": true
        })));
        assert!(mapped.shift);
        assert!(mapped.control);
        assert!(mapped.alt);
        assert!(mapped.meta);
        assert!(modifiers(None).is_empty());
    }
}
