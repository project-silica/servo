//! USB HID keyboard usages (what `silica.ui.Surface` reports) as winit keys.

use silica_sdk::ui::keymap::KeymapId;
use smol_str::SmolStr;

use crate::keyboard::{Key, KeyCode, KeyLocation, ModifiersKeys, NamedKey, NativeKey, NativeKeyCode, PhysicalKey};

pub(super) const FIRST_MODIFIER: u16 = 0xE0;
const LAST_MODIFIER: u16 = 0xE7;

pub(super) fn is_modifier(usage: u16) -> bool {
    (FIRST_MODIFIER..=LAST_MODIFIER).contains(&usage)
}

/// The side-specific modifier a usage is.
pub(super) fn modifier_key(usage: u16) -> ModifiersKeys {
    match usage {
        0xE0 => ModifiersKeys::LCONTROL,
        0xE1 => ModifiersKeys::LSHIFT,
        0xE2 => ModifiersKeys::LALT,
        0xE3 => ModifiersKeys::LSUPER,
        0xE4 => ModifiersKeys::RCONTROL,
        0xE5 => ModifiersKeys::RSHIFT,
        0xE6 => ModifiersKeys::RALT,
        0xE7 => ModifiersKeys::RSUPER,
        _ => ModifiersKeys::empty(),
    }
}

pub(super) fn physical(usage: u16) -> PhysicalKey {
    use KeyCode::*;
    const LETTERS: [KeyCode; 26] = [
        KeyA, KeyB, KeyC, KeyD, KeyE, KeyF, KeyG, KeyH, KeyI, KeyJ, KeyK, KeyL, KeyM, KeyN, KeyO, KeyP, KeyQ, KeyR, KeyS,
        KeyT, KeyU, KeyV, KeyW, KeyX, KeyY, KeyZ,
    ];
    const DIGITS: [KeyCode; 10] =
        [Digit1, Digit2, Digit3, Digit4, Digit5, Digit6, Digit7, Digit8, Digit9, Digit0];
    const FUNCTION: [KeyCode; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    const FUNCTION_HIGH: [KeyCode; 12] = [F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24];
    const NUMPAD: [KeyCode; 10] =
        [Numpad1, Numpad2, Numpad3, Numpad4, Numpad5, Numpad6, Numpad7, Numpad8, Numpad9, Numpad0];
    let code = match usage {
        0x04..=0x1D => LETTERS[usize::from(usage - 0x04)],
        0x1E..=0x27 => DIGITS[usize::from(usage - 0x1E)],
        0x28 => Enter,
        0x29 => Escape,
        0x2A => Backspace,
        0x2B => Tab,
        0x2C => Space,
        0x2D => Minus,
        0x2E => Equal,
        0x2F => BracketLeft,
        0x30 => BracketRight,
        0x31 | 0x32 => Backslash,
        0x33 => Semicolon,
        0x34 => Quote,
        0x35 => Backquote,
        0x36 => Comma,
        0x37 => Period,
        0x38 => Slash,
        0x39 => CapsLock,
        0x3A..=0x45 => FUNCTION[usize::from(usage - 0x3A)],
        0x46 => PrintScreen,
        0x47 => ScrollLock,
        0x48 => Pause,
        0x49 => Insert,
        0x4A => Home,
        0x4B => PageUp,
        0x4C => Delete,
        0x4D => End,
        0x4E => PageDown,
        0x4F => ArrowRight,
        0x50 => ArrowLeft,
        0x51 => ArrowDown,
        0x52 => ArrowUp,
        0x53 => NumLock,
        0x54 => NumpadDivide,
        0x55 => NumpadMultiply,
        0x56 => NumpadSubtract,
        0x57 => NumpadAdd,
        0x58 => NumpadEnter,
        0x59..=0x62 => NUMPAD[usize::from(usage - 0x59)],
        0x63 => NumpadDecimal,
        0x64 => IntlBackslash,
        0x65 => ContextMenu,
        0x67 => NumpadEqual,
        0x68..=0x73 => FUNCTION_HIGH[usize::from(usage - 0x68)],
        0x7F => AudioVolumeMute,
        0x80 => AudioVolumeUp,
        0x81 => AudioVolumeDown,
        0x85 => NumpadComma,
        0x87 => IntlRo,
        0x88 => KanaMode,
        0x89 => IntlYen,
        0x8A => Convert,
        0x8B => NonConvert,
        0x90 => Lang1,
        0x91 => Lang2,
        0xE0 => ControlLeft,
        0xE1 => ShiftLeft,
        0xE2 => AltLeft,
        0xE3 => SuperLeft,
        0xE4 => ControlRight,
        0xE5 => ShiftRight,
        0xE6 => AltRight,
        0xE7 => SuperRight,
        _ => return PhysicalKey::Unidentified(NativeKeyCode::Unidentified),
    };
    PhysicalKey::Code(code)
}

/// The key a usage names whatever the layout.
fn named(usage: u16) -> Option<NamedKey> {
    use NamedKey::*;
    const FUNCTION: [NamedKey; 12] = [F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12];
    const FUNCTION_HIGH: [NamedKey; 12] = [F13, F14, F15, F16, F17, F18, F19, F20, F21, F22, F23, F24];
    Some(match usage {
        0x28 | 0x58 => Enter,
        0x29 => Escape,
        0x2A => Backspace,
        0x2B => Tab,
        0x2C => Space,
        0x39 => CapsLock,
        0x3A..=0x45 => FUNCTION[usize::from(usage - 0x3A)],
        0x46 => PrintScreen,
        0x47 => ScrollLock,
        0x48 => Pause,
        0x49 => Insert,
        0x4A => Home,
        0x4B => PageUp,
        0x4C => Delete,
        0x4D => End,
        0x4E => PageDown,
        0x4F => ArrowRight,
        0x50 => ArrowLeft,
        0x51 => ArrowDown,
        0x52 => ArrowUp,
        0x53 => NumLock,
        0x65 => ContextMenu,
        0x68..=0x73 => FUNCTION_HIGH[usize::from(usage - 0x68)],
        0x7F => AudioVolumeMute,
        0x80 => AudioVolumeUp,
        0x81 => AudioVolumeDown,
        0x88 => KanaMode,
        0x8A => Convert,
        0x8B => NonConvert,
        0xE0 | 0xE4 => Control,
        0xE1 | 0xE5 => Shift,
        0xE2 | 0xE6 => Alt,
        0xE3 | 0xE7 => Super,
        _ => return None,
    })
}

pub(super) fn location(usage: u16) -> KeyLocation {
    match usage {
        0x53..=0x63 | 0x67 | 0x85 => KeyLocation::Numpad,
        0xE0..=0xE3 => KeyLocation::Left,
        0xE4..=0xE7 => KeyLocation::Right,
        _ => KeyLocation::Standard,
    }
}

/// What one key press or release means.
pub(super) struct Meaning {
    pub logical: Key,
    pub without_modifiers: Key,
    /// Text the press types.
    pub text: Option<SmolStr>,
    /// The same with Ctrl applied.
    pub text_with_all_modifiers: Option<SmolStr>,
}

/// `ch` is the character the compositor found for the key, 0 when the key has
/// none or is pressed with Ctrl, Alt or Super: then nothing is typed, and the
/// key is named by the character the layout gives it.
pub(super) fn meaning(usage: u16, ch: u32, pressed: bool, shift: bool, ctrl: bool, layout: KeymapId) -> Meaning {
    let typed = char::from_u32(ch).filter(|c| *c != '\0' && !c.is_control());
    let on_layout = |shift: bool| {
        let c = layout.translate(usage, shift, false, false)?;
        // A layout without Latin letters still has the Latin shortcuts.
        if c.is_ascii() { Some(c) } else { KeymapId::Us.translate(usage, shift, false, false) }
    };
    let character = |c: char| Key::Character(SmolStr::from_iter([c]));
    let unknown = || Key::Unidentified(NativeKey::Unidentified);

    if let Some(name) = named(usage) {
        let text = match name {
            NamedKey::Enter => Some("\r"),
            NamedKey::Tab => Some("\t"),
            NamedKey::Space => Some(" "),
            NamedKey::Backspace => Some("\u{8}"),
            NamedKey::Escape => Some("\u{1b}"),
            NamedKey::Delete => Some("\u{7f}"),
            _ => None,
        }
        .filter(|_| pressed)
        .map(SmolStr::new);
        return Meaning {
            logical: Key::Named(name),
            without_modifiers: Key::Named(name),
            text_with_all_modifiers: text.clone(),
            text,
        };
    }
    let text = typed.filter(|_| pressed).map(|c| SmolStr::from_iter([c]));
    let control = on_layout(false).filter(|c| ctrl && pressed && ('a'..='z').contains(c));
    Meaning {
        logical: typed.or_else(|| on_layout(shift)).map_or_else(unknown, character),
        without_modifiers: layout.translate(usage, false, false, false).map_or_else(unknown, character),
        text_with_all_modifiers: match control {
            Some(c) => Some(SmolStr::from_iter([char::from(c as u8 & 0x1f)])),
            None => text.clone(),
        },
        text,
    }
}
