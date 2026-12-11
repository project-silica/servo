/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Translation from Silica USB HID keyboard usage codes (`UiEvent::Key`) into
//! both `egui::Key` (browser chrome) and `servo::KeyboardEvent` (web content).

use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use servo::KeyboardEvent;
use silica_protocols::ui::events::{MOD_ALT, MOD_CTRL, MOD_SHIFT, MOD_SUPER};

pub fn silica_mods_to_egui(mods: u8) -> egui::Modifiers {
    let ctrl = (mods & MOD_CTRL) != 0;
    egui::Modifiers {
        alt: (mods & MOD_ALT) != 0,
        ctrl,
        shift: (mods & MOD_SHIFT) != 0,
        mac_cmd: false,
        command: ctrl,
    }
}

pub fn silica_mods_to_servo(mods: u8) -> Modifiers {
    let mut out = Modifiers::empty();
    if (mods & MOD_SHIFT) != 0 {
        out.insert(Modifiers::SHIFT);
    }
    if (mods & MOD_CTRL) != 0 {
        out.insert(Modifiers::CONTROL);
    }
    if (mods & MOD_ALT) != 0 {
        out.insert(Modifiers::ALT);
    }
    if (mods & MOD_SUPER) != 0 {
        out.insert(Modifiers::META);
    }
    out
}

/// Map a USB HID keyboard usage ID (Usage Page 0x07) to an `egui::Key`.
pub fn hid_usage_to_egui_key(usage: u16) -> Option<egui::Key> {
    use egui::Key as EK;
    Some(match usage {
        0x04 => EK::A,
        0x05 => EK::B,
        0x06 => EK::C,
        0x07 => EK::D,
        0x08 => EK::E,
        0x09 => EK::F,
        0x0A => EK::G,
        0x0B => EK::H,
        0x0C => EK::I,
        0x0D => EK::J,
        0x0E => EK::K,
        0x0F => EK::L,
        0x10 => EK::M,
        0x11 => EK::N,
        0x12 => EK::O,
        0x13 => EK::P,
        0x14 => EK::Q,
        0x15 => EK::R,
        0x16 => EK::S,
        0x17 => EK::T,
        0x18 => EK::U,
        0x19 => EK::V,
        0x1A => EK::W,
        0x1B => EK::X,
        0x1C => EK::Y,
        0x1D => EK::Z,
        0x1E => EK::Num1,
        0x1F => EK::Num2,
        0x20 => EK::Num3,
        0x21 => EK::Num4,
        0x22 => EK::Num5,
        0x23 => EK::Num6,
        0x24 => EK::Num7,
        0x25 => EK::Num8,
        0x26 => EK::Num9,
        0x27 => EK::Num0,
        0x28 => EK::Enter,
        0x29 => EK::Escape,
        0x2A => EK::Backspace,
        0x2B => EK::Tab,
        0x2C => EK::Space,
        0x2D => EK::Minus,
        0x2E => EK::Equals,
        0x2F => EK::OpenBracket,
        0x30 => EK::CloseBracket,
        0x31 => EK::Backslash,
        0x33 => EK::Semicolon,
        0x34 => EK::Quote,
        0x35 => EK::Backtick,
        0x36 => EK::Comma,
        0x37 => EK::Period,
        0x38 => EK::Slash,
        0x3A => EK::F1,
        0x3B => EK::F2,
        0x3C => EK::F3,
        0x3D => EK::F4,
        0x3E => EK::F5,
        0x3F => EK::F6,
        0x40 => EK::F7,
        0x41 => EK::F8,
        0x42 => EK::F9,
        0x43 => EK::F10,
        0x44 => EK::F11,
        0x45 => EK::F12,
        0x49 => EK::Insert,
        0x4A => EK::Home,
        0x4B => EK::PageUp,
        0x4C => EK::Delete,
        0x4D => EK::End,
        0x4E => EK::PageDown,
        0x4F => EK::ArrowRight,
        0x50 => EK::ArrowLeft,
        0x51 => EK::ArrowDown,
        0x52 => EK::ArrowUp,
        _ => return None,
    })
}

/// Build a `servo::KeyboardEvent` from a Silica `UiEvent::Key`.
pub fn silica_key_to_servo(
    usage: u16,
    pressed: bool,
    repeat: bool,
    mods: u8,
    ch: u32,
) -> KeyboardEvent {
    let state = if pressed {
        KeyState::Down
    } else {
        KeyState::Up
    };
    let modifiers = silica_mods_to_servo(mods);
    let code = hid_usage_to_code(usage);
    let key = match usage {
        0x28 => Key::Named(NamedKey::Enter),
        0x29 => Key::Named(NamedKey::Escape),
        0x2A => Key::Named(NamedKey::Backspace),
        0x2B => Key::Named(NamedKey::Tab),
        0x3A => Key::Named(NamedKey::F1),
        0x3B => Key::Named(NamedKey::F2),
        0x3C => Key::Named(NamedKey::F3),
        0x3D => Key::Named(NamedKey::F4),
        0x3E => Key::Named(NamedKey::F5),
        0x3F => Key::Named(NamedKey::F6),
        0x40 => Key::Named(NamedKey::F7),
        0x41 => Key::Named(NamedKey::F8),
        0x42 => Key::Named(NamedKey::F9),
        0x43 => Key::Named(NamedKey::F10),
        0x44 => Key::Named(NamedKey::F11),
        0x45 => Key::Named(NamedKey::F12),
        0x49 => Key::Named(NamedKey::Insert),
        0x4A => Key::Named(NamedKey::Home),
        0x4B => Key::Named(NamedKey::PageUp),
        0x4C => Key::Named(NamedKey::Delete),
        0x4D => Key::Named(NamedKey::End),
        0x4E => Key::Named(NamedKey::PageDown),
        0x4F => Key::Named(NamedKey::ArrowRight),
        0x50 => Key::Named(NamedKey::ArrowLeft),
        0x51 => Key::Named(NamedKey::ArrowDown),
        0x52 => Key::Named(NamedKey::ArrowUp),
        0xE0 | 0xE4 => Key::Named(NamedKey::Control),
        0xE1 | 0xE5 => Key::Named(NamedKey::Shift),
        0xE2 | 0xE6 => Key::Named(NamedKey::Alt),
        0xE3 | 0xE7 => Key::Named(NamedKey::Meta),
        _ => {
            if let Some(c) = char::from_u32(ch).filter(|c| !c.is_control()) {
                Key::Character(c.to_string())
            } else if let Some(fallback) = hid_usage_ascii(usage, (mods & MOD_SHIFT) != 0) {
                Key::Character(fallback.to_string())
            } else {
                Key::Named(NamedKey::Unidentified)
            }
        },
    };

    KeyboardEvent::new_without_event(
        state,
        key,
        code,
        Location::Standard,
        modifiers,
        repeat,
        false,
    )
}

fn hid_usage_to_code(usage: u16) -> Code {
    match usage {
        0x04 => Code::KeyA,
        0x05 => Code::KeyB,
        0x06 => Code::KeyC,
        0x07 => Code::KeyD,
        0x08 => Code::KeyE,
        0x09 => Code::KeyF,
        0x0A => Code::KeyG,
        0x0B => Code::KeyH,
        0x0C => Code::KeyI,
        0x0D => Code::KeyJ,
        0x0E => Code::KeyK,
        0x0F => Code::KeyL,
        0x10 => Code::KeyM,
        0x11 => Code::KeyN,
        0x12 => Code::KeyO,
        0x13 => Code::KeyP,
        0x14 => Code::KeyQ,
        0x15 => Code::KeyR,
        0x16 => Code::KeyS,
        0x17 => Code::KeyT,
        0x18 => Code::KeyU,
        0x19 => Code::KeyV,
        0x1A => Code::KeyW,
        0x1B => Code::KeyX,
        0x1C => Code::KeyY,
        0x1D => Code::KeyZ,
        0x1E => Code::Digit1,
        0x1F => Code::Digit2,
        0x20 => Code::Digit3,
        0x21 => Code::Digit4,
        0x22 => Code::Digit5,
        0x23 => Code::Digit6,
        0x24 => Code::Digit7,
        0x25 => Code::Digit8,
        0x26 => Code::Digit9,
        0x27 => Code::Digit0,
        0x28 => Code::Enter,
        0x29 => Code::Escape,
        0x2A => Code::Backspace,
        0x2B => Code::Tab,
        0x2C => Code::Space,
        0x2D => Code::Minus,
        0x2E => Code::Equal,
        0x2F => Code::BracketLeft,
        0x30 => Code::BracketRight,
        0x31 => Code::Backslash,
        0x33 => Code::Semicolon,
        0x34 => Code::Quote,
        0x35 => Code::Backquote,
        0x36 => Code::Comma,
        0x37 => Code::Period,
        0x38 => Code::Slash,
        0x4A => Code::Home,
        0x4B => Code::PageUp,
        0x4C => Code::Delete,
        0x4D => Code::End,
        0x4E => Code::PageDown,
        0x4F => Code::ArrowRight,
        0x50 => Code::ArrowLeft,
        0x51 => Code::ArrowDown,
        0x52 => Code::ArrowUp,
        _ => Code::Unidentified,
    }
}

fn hid_usage_ascii(usage: u16, shift: bool) -> Option<char> {
    let c = match usage {
        0x04..=0x1D => (b'a' + (usage - 0x04) as u8) as char,
        0x1E..=0x26 => (b'1' + (usage - 0x1E) as u8) as char,
        0x27 => '0',
        0x2C => ' ',
        _ => return None,
    };
    if shift && c.is_ascii_lowercase() {
        Some(c.to_ascii_uppercase())
    } else {
        Some(c)
    }
}
