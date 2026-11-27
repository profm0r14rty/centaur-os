//! Translate raw input events into shell editor keys.
//!
//! The kernel delivers logical [`KeyCode`]s plus press/release flags. This
//! module tracks modifiers and applies the US layout via `centaur-input`, so the
//! shell and editor share exactly the same key interpretation.

use centaur_abi::{InputEvent, INPUT_FLAG_PRESSED};
use centaur_input::{character, KeyCode, KeyEvent, KeyState, Modifiers};
use centaur_shell_core::editor::Key;

/// Map a numeric key code to its enum value.
pub fn keycode(code: u32) -> Option<KeyCode> {
    const TABLE: &[(u32, KeyCode)] = &[
        (KeyCode::A as u32, KeyCode::A),
        (KeyCode::B as u32, KeyCode::B),
        (KeyCode::C as u32, KeyCode::C),
        (KeyCode::D as u32, KeyCode::D),
        (KeyCode::E as u32, KeyCode::E),
        (KeyCode::F as u32, KeyCode::F),
        (KeyCode::G as u32, KeyCode::G),
        (KeyCode::H as u32, KeyCode::H),
        (KeyCode::I as u32, KeyCode::I),
        (KeyCode::J as u32, KeyCode::J),
        (KeyCode::K as u32, KeyCode::K),
        (KeyCode::L as u32, KeyCode::L),
        (KeyCode::M as u32, KeyCode::M),
        (KeyCode::N as u32, KeyCode::N),
        (KeyCode::O as u32, KeyCode::O),
        (KeyCode::P as u32, KeyCode::P),
        (KeyCode::Q as u32, KeyCode::Q),
        (KeyCode::R as u32, KeyCode::R),
        (KeyCode::S as u32, KeyCode::S),
        (KeyCode::T as u32, KeyCode::T),
        (KeyCode::U as u32, KeyCode::U),
        (KeyCode::V as u32, KeyCode::V),
        (KeyCode::W as u32, KeyCode::W),
        (KeyCode::X as u32, KeyCode::X),
        (KeyCode::Y as u32, KeyCode::Y),
        (KeyCode::Z as u32, KeyCode::Z),
        (KeyCode::Digit0 as u32, KeyCode::Digit0),
        (KeyCode::Digit1 as u32, KeyCode::Digit1),
        (KeyCode::Digit2 as u32, KeyCode::Digit2),
        (KeyCode::Digit3 as u32, KeyCode::Digit3),
        (KeyCode::Digit4 as u32, KeyCode::Digit4),
        (KeyCode::Digit5 as u32, KeyCode::Digit5),
        (KeyCode::Digit6 as u32, KeyCode::Digit6),
        (KeyCode::Digit7 as u32, KeyCode::Digit7),
        (KeyCode::Digit8 as u32, KeyCode::Digit8),
        (KeyCode::Digit9 as u32, KeyCode::Digit9),
        (KeyCode::Space as u32, KeyCode::Space),
        (KeyCode::Enter as u32, KeyCode::Enter),
        (KeyCode::KpEnter as u32, KeyCode::KpEnter),
        (KeyCode::Tab as u32, KeyCode::Tab),
        (KeyCode::Backspace as u32, KeyCode::Backspace),
        (KeyCode::Delete as u32, KeyCode::Delete),
        (KeyCode::Home as u32, KeyCode::Home),
        (KeyCode::End as u32, KeyCode::End),
        (KeyCode::Escape as u32, KeyCode::Escape),
        (KeyCode::LeftShift as u32, KeyCode::LeftShift),
        (KeyCode::RightShift as u32, KeyCode::RightShift),
        (KeyCode::LeftCtrl as u32, KeyCode::LeftCtrl),
        (KeyCode::RightCtrl as u32, KeyCode::RightCtrl),
        (KeyCode::LeftAlt as u32, KeyCode::LeftAlt),
        (KeyCode::RightAlt as u32, KeyCode::RightAlt),
        (KeyCode::Minus as u32, KeyCode::Minus),
        (KeyCode::Equal as u32, KeyCode::Equal),
        (KeyCode::LeftBracket as u32, KeyCode::LeftBracket),
        (KeyCode::RightBracket as u32, KeyCode::RightBracket),
        (KeyCode::Backslash as u32, KeyCode::Backslash),
        (KeyCode::Semicolon as u32, KeyCode::Semicolon),
        (KeyCode::Apostrophe as u32, KeyCode::Apostrophe),
        (KeyCode::Backtick as u32, KeyCode::Backtick),
        (KeyCode::Comma as u32, KeyCode::Comma),
        (KeyCode::Period as u32, KeyCode::Period),
        (KeyCode::Slash as u32, KeyCode::Slash),
        (KeyCode::ArrowUp as u32, KeyCode::ArrowUp),
        (KeyCode::ArrowDown as u32, KeyCode::ArrowDown),
        (KeyCode::ArrowLeft as u32, KeyCode::ArrowLeft),
        (KeyCode::ArrowRight as u32, KeyCode::ArrowRight),
    ];
    TABLE
        .iter()
        .find(|(value, _)| *value == code)
        .map(|(_, key)| *key)
}

/// Stateful key translation.
pub struct KeyMapper {
    modifiers: Modifiers,
}

impl Default for KeyMapper {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyMapper {
    /// A mapper with no modifiers held.
    pub fn new() -> Self {
        Self {
            modifiers: Modifiers {
                shift: false,
                ctrl: false,
                alt: false,
                meta: false,
                caps_lock: false,
                num_lock: false,
                scroll_lock: false,
            },
        }
    }

    /// Translate one raw event, or `None` for modifier/release events.
    pub fn translate(&mut self, event: &InputEvent) -> Option<Key> {
        let code = keycode(event.code)?;
        let pressed = event.flags & INPUT_FLAG_PRESSED != 0;
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        let key_event = KeyEvent {
            code,
            state,
            extended: false,
        };
        if self.modifiers.update(&key_event) {
            return None;
        }
        if !pressed {
            return None;
        }
        let key = match code {
            KeyCode::Enter | KeyCode::KpEnter => Key::Enter,
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Delete => Key::Delete,
            KeyCode::Home => Key::Home,
            KeyCode::End => Key::End,
            KeyCode::Tab => Key::Tab,
            KeyCode::Escape => Key::CtrlC,
            KeyCode::ArrowLeft => Key::Left,
            KeyCode::ArrowRight => Key::Right,
            KeyCode::ArrowUp => Key::Up,
            KeyCode::ArrowDown => Key::Down,
            _ => {
                if self.modifiers.ctrl {
                    match code {
                        KeyCode::A => Key::CtrlA,
                        KeyCode::C => Key::CtrlC,
                        KeyCode::D => Key::CtrlD,
                        KeyCode::E => Key::CtrlE,
                        KeyCode::K => Key::CtrlK,
                        KeyCode::U => Key::CtrlU,
                        KeyCode::W => Key::CtrlW,
                        KeyCode::Y => Key::CtrlY,
                        _ => return None,
                    }
                } else {
                    Key::Char(character(code, &self.modifiers)?)
                }
            }
        };
        Some(key)
    }
}
