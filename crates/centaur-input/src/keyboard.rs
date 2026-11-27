//! PS/2 scancode set 2 decoding, US layout, modifiers, and key repeat.

/// A key independent of the physical scancode set.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    /// Letter `A`..`Z`.
    A,
    /// Letter B.
    B,
    /// Letter C.
    C,
    /// Letter D.
    D,
    /// Letter E.
    E,
    /// Letter F.
    F,
    /// Letter G.
    G,
    /// Letter H,
    H,
    /// Letter I.
    I,
    /// Letter J.
    J,
    /// Letter K.
    K,
    /// Letter L.
    L,
    /// Letter M.
    M,
    /// Letter N.
    N,
    /// Letter O.
    O,
    /// Letter P.
    P,
    /// Letter Q.
    Q,
    /// Letter R.
    R,
    /// Letter S.
    S,
    /// Letter T.
    T,
    /// Letter U.
    U,
    /// Letter V.
    V,
    /// Letter W.
    W,
    /// Letter X.
    X,
    /// Letter Y.
    Y,
    /// Letter Z.
    Z,
    /// Digit `0`.
    Digit0,
    /// Digit `1`.
    Digit1,
    /// Digit `2`.
    Digit2,
    /// Digit `3`.
    Digit3,
    /// Digit `4`.
    Digit4,
    /// Digit `5`.
    Digit5,
    /// Digit `6`.
    Digit6,
    /// Digit `7`.
    Digit7,
    /// Digit `8`.
    Digit8,
    /// Digit `9`.
    Digit9,
    /// Escape.
    Escape,
    /// Tab.
    Tab,
    /// Backspace.
    Backspace,
    /// Enter (`Return`).
    Enter,
    /// Space.
    Space,
    /// `-` / `_`.
    Minus,
    /// `=` / `+`.
    Equal,
    /// `[` / `{`.
    LeftBracket,
    /// `]` / `}`.
    RightBracket,
    /// `\` / `|`.
    Backslash,
    /// `;` / `:`.
    Semicolon,
    /// `'` / `"`.
    Apostrophe,
    /// `` ` `` / `~`.
    Backtick,
    /// `,` / `<`.
    Comma,
    /// `.` / `>`.
    Period,
    /// `/` / `?`.
    Slash,
    /// Caps Lock.
    CapsLock,
    /// Left Shift.
    LeftShift,
    /// Right Shift.
    RightShift,
    /// Left Control.
    LeftCtrl,
    /// Right Control.
    RightCtrl,
    /// Left Alt.
    LeftAlt,
    /// Right Alt (AltGr).
    RightAlt,
    /// Left GUI/Windows key.
    LeftMeta,
    /// Right GUI/Windows key.
    RightMeta,
    /// Context-menu key.
    Menu,
    /// Function key F1.
    F1,
    /// Function key F2.
    F2,
    /// Function key F3.
    F3,
    /// Function key F4.
    F4,
    /// Function key F5.
    F5,
    /// Function key F6.
    F6,
    /// Function key F7.
    F7,
    /// Function key F8.
    F8,
    /// Function key F9.
    F9,
    /// Function key F10.
    F10,
    /// Function key F11.
    F11,
    /// Function key F12.
    F12,
    /// Print Screen.
    PrintScreen,
    /// Scroll Lock.
    ScrollLock,
    /// Pause/Break.
    Pause,
    /// Insert.
    Insert,
    /// Delete.
    Delete,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Up arrow.
    ArrowUp,
    /// Down arrow.
    ArrowDown,
    /// Left arrow.
    ArrowLeft,
    /// Right arrow.
    ArrowRight,
    /// Num Lock.
    NumLock,
    /// Keypad `/`.
    KpDivide,
    /// Keypad `*`.
    KpMultiply,
    /// Keypad `-`.
    KpMinus,
    /// Keypad `+`.
    KpPlus,
    /// Keypad Enter.
    KpEnter,
    /// Keypad `.`.
    KpPeriod,
    /// Keypad `0`.
    Kp0,
    /// Keypad `1`.
    Kp1,
    /// Keypad `2`.
    Kp2,
    /// Keypad `3`.
    Kp3,
    /// Keypad `4`.
    Kp4,
    /// Keypad `5`.
    Kp5,
    /// Keypad `6`.
    Kp6,
    /// Keypad `7`.
    Kp7,
    /// Keypad `8`.
    Kp8,
    /// Keypad `9`.
    Kp9,
}

/// Whether a key transition is a press or a release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyState {
    /// The key went down (or repeated).
    Pressed,
    /// The key came up.
    Released,
}

/// One keyboard transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyEvent {
    /// Logical key.
    pub code: KeyCode,
    /// Press or release.
    pub state: KeyState,
    /// `true` for the `E0`-prefixed form of a key.
    pub extended: bool,
}

impl KeyEvent {
    /// Construct a press event.
    pub const fn pressed(code: KeyCode) -> Self {
        Self {
            code,
            state: KeyState::Pressed,
            extended: false,
        }
    }

    /// Construct a release event.
    pub const fn released(code: KeyCode) -> Self {
        Self {
            code,
            state: KeyState::Released,
            extended: false,
        }
    }

    /// `true` for a press (including a repeated press).
    pub const fn is_press(&self) -> bool {
        matches!(self.state, KeyState::Pressed)
    }
}

/// Modifier and lock-key state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    /// A shift key is held.
    pub shift: bool,
    /// A control key is held.
    pub ctrl: bool,
    /// An alt key is held.
    pub alt: bool,
    /// A GUI/meta key is held.
    pub meta: bool,
    /// Caps Lock is toggled on.
    pub caps_lock: bool,
    /// Num Lock is toggled on.
    pub num_lock: bool,
    /// Scroll Lock is toggled on.
    pub scroll_lock: bool,
}

impl Modifiers {
    /// Update the state for one event.
    ///
    /// Lock keys toggle on press only. Returns `true` when the event was a
    /// modifier, so callers can avoid emitting it as a character.
    pub fn update(&mut self, event: &KeyEvent) -> bool {
        let pressed = event.is_press();
        match event.code {
            KeyCode::LeftShift | KeyCode::RightShift => {
                self.shift = pressed;
                true
            }
            KeyCode::LeftCtrl | KeyCode::RightCtrl => {
                self.ctrl = pressed;
                true
            }
            KeyCode::LeftAlt | KeyCode::RightAlt => {
                self.alt = pressed;
                true
            }
            KeyCode::LeftMeta | KeyCode::RightMeta => {
                self.meta = pressed;
                true
            }
            KeyCode::CapsLock => {
                if pressed {
                    self.caps_lock = !self.caps_lock;
                }
                true
            }
            KeyCode::NumLock => {
                if pressed {
                    self.num_lock = !self.num_lock;
                }
                true
            }
            KeyCode::ScrollLock => {
                if pressed {
                    self.scroll_lock = !self.scroll_lock;
                }
                true
            }
            _ => false,
        }
    }

    /// Clear all held (non-lock) modifiers, for focus loss or controller reset.
    pub fn clear_held(&mut self) {
        self.shift = false;
        self.ctrl = false;
        self.alt = false;
        self.meta = false;
    }
}

/// Decoder state between bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Extended,
    Break,
    ExtendedBreak,
    Pause(u8),
}

/// Incremental set-2 scancode decoder.
#[derive(Clone, Debug)]
pub struct ScancodeDecoder {
    state: State,
}

impl Default for ScancodeDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl ScancodeDecoder {
    /// A decoder in the ground state.
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
        }
    }

    /// Reset the decoder after a controller error or resynchronisation.
    pub fn reset(&mut self) {
        self.state = State::Ground;
    }

    /// Feed one byte from port `0x60`.
    ///
    /// Returns zero or one event. Controller responses (`0xFA` ACK, `0xEE`
    /// echo, `0xAA` self-test pass, `0x00`) are discarded.
    pub fn push(&mut self, byte: u8) -> Option<KeyEvent> {
        let state = self.state;
        self.state = State::Ground;
        match state {
            State::Ground => match byte {
                0xE0 => {
                    self.state = State::Extended;
                    None
                }
                0xE1 => {
                    // Pause is E1 1D 45 E1 9D C5. Consume the five remaining
                    // bytes so they cannot be mistaken for key presses.
                    self.state = State::Pause(0);
                    None
                }
                0xF0 => {
                    self.state = State::Break;
                    None
                }
                _ => self.decode(byte, false, KeyState::Pressed),
            },
            State::Extended => match byte {
                0xE0 => {
                    self.state = State::Extended;
                    None
                }
                0xF0 => {
                    self.state = State::ExtendedBreak;
                    None
                }
                _ => self.decode(byte, true, KeyState::Pressed),
            },
            State::Break => self.decode(byte, false, KeyState::Released),
            State::ExtendedBreak => self.decode(byte, true, KeyState::Released),
            State::Pause(count) => {
                if count >= 4 {
                    None
                } else {
                    self.state = State::Pause(count + 1);
                    None
                }
            }
        }
    }

    fn decode(&mut self, byte: u8, extended: bool, state: KeyState) -> Option<KeyEvent> {
        let code = decode_code(byte, extended)?;
        Some(KeyEvent {
            code,
            state,
            extended,
        })
    }
}

/// Map one set-2 make code to a logical key.
fn decode_code(byte: u8, extended: bool) -> Option<KeyCode> {
    if extended {
        return match byte {
            0x10 => Some(KeyCode::PrintScreen),
            0x11 => Some(KeyCode::RightAlt),
            0x14 => Some(KeyCode::RightCtrl),
            0x1F => Some(KeyCode::LeftMeta),
            0x27 => Some(KeyCode::RightMeta),
            0x2F => Some(KeyCode::Menu),
            0x4A => Some(KeyCode::KpDivide),
            0x5A => Some(KeyCode::KpEnter),
            0x69 => Some(KeyCode::End),
            0x6B => Some(KeyCode::ArrowLeft),
            0x6C => Some(KeyCode::Home),
            0x70 => Some(KeyCode::Insert),
            0x71 => Some(KeyCode::Delete),
            0x72 => Some(KeyCode::ArrowDown),
            0x74 => Some(KeyCode::ArrowRight),
            0x75 => Some(KeyCode::ArrowUp),
            0x7A => Some(KeyCode::PageDown),
            0x7D => Some(KeyCode::PageUp),
            _ => None,
        };
    }
    Some(match byte {
        0x01 => KeyCode::F9,
        0x03 => KeyCode::F5,
        0x04 => KeyCode::F3,
        0x05 => KeyCode::F1,
        0x06 => KeyCode::F2,
        0x07 => KeyCode::F12,
        0x09 => KeyCode::F10,
        0x0A => KeyCode::F8,
        0x0B => KeyCode::F6,
        0x0C => KeyCode::F4,
        0x0D => KeyCode::Tab,
        0x0E => KeyCode::Backtick,
        0x11 => KeyCode::LeftAlt,
        0x12 => KeyCode::LeftShift,
        0x14 => KeyCode::LeftCtrl,
        0x15 => KeyCode::Q,
        0x16 => KeyCode::Digit1,
        0x1A => KeyCode::Z,
        0x1B => KeyCode::S,
        0x1C => KeyCode::A,
        0x1D => KeyCode::W,
        0x1E => KeyCode::Digit2,
        0x21 => KeyCode::C,
        0x22 => KeyCode::X,
        0x23 => KeyCode::D,
        0x24 => KeyCode::E,
        0x25 => KeyCode::Digit4,
        0x26 => KeyCode::Digit3,
        0x29 => KeyCode::Space,
        0x2A => KeyCode::V,
        0x2B => KeyCode::F,
        0x2C => KeyCode::T,
        0x2D => KeyCode::R,
        0x2E => KeyCode::Digit5,
        0x31 => KeyCode::N,
        0x32 => KeyCode::B,
        0x33 => KeyCode::H,
        0x34 => KeyCode::G,
        0x35 => KeyCode::Y,
        0x36 => KeyCode::Digit6,
        0x39 => KeyCode::Space,
        0x3A => KeyCode::M,
        0x3B => KeyCode::J,
        0x3C => KeyCode::U,
        0x3D => KeyCode::Digit7,
        0x3E => KeyCode::Digit8,
        0x41 => KeyCode::Comma,
        0x42 => KeyCode::K,
        0x43 => KeyCode::I,
        0x44 => KeyCode::O,
        0x45 => KeyCode::Digit0,
        0x46 => KeyCode::Digit9,
        0x49 => KeyCode::Period,
        0x4A => KeyCode::KpMinus,
        0x4B => KeyCode::L,
        0x4C => KeyCode::Semicolon,
        0x4D => KeyCode::P,
        0x4E => KeyCode::KpPlus,
        0x51 => KeyCode::RightBracket,
        0x54 => KeyCode::LeftBracket,
        0x55 => KeyCode::Equal,
        0x58 => KeyCode::CapsLock,
        0x59 => KeyCode::RightShift,
        0x5A => KeyCode::Enter,
        0x5B => KeyCode::RightBracket,
        0x5D => KeyCode::Backslash,
        0x61 => KeyCode::Backslash,
        0x66 => KeyCode::Backspace,
        0x69 => KeyCode::Kp1,
        0x6B => KeyCode::Kp4,
        0x6C => KeyCode::Kp7,
        0x70 => KeyCode::Kp0,
        0x71 => KeyCode::KpPeriod,
        0x72 => KeyCode::Kp2,
        0x73 => KeyCode::Kp5,
        0x74 => KeyCode::Kp6,
        0x75 => KeyCode::Kp8,
        0x76 => KeyCode::Escape,
        0x77 => KeyCode::NumLock,
        0x78 => KeyCode::F11,
        0x79 => KeyCode::KpPlus,
        0x7A => KeyCode::Kp3,
        0x7B => KeyCode::KpMinus,
        0x7C => KeyCode::KpMultiply,
        0x7D => KeyCode::Kp9,
        0x7E => KeyCode::ScrollLock,
        0x83 => KeyCode::F7,
        _ => return None,
    })
}

/// Translate a key to a US-layout character, honouring shift and Caps Lock.
pub fn character(code: KeyCode, modifiers: &Modifiers) -> Option<char> {
    let shift = modifiers.shift;
    let letter = |lower: char, upper: char| {
        Some(if shift ^ modifiers.caps_lock {
            upper
        } else {
            lower
        })
    };
    match code {
        KeyCode::A => letter('a', 'A'),
        KeyCode::B => letter('b', 'B'),
        KeyCode::C => letter('c', 'C'),
        KeyCode::D => letter('d', 'D'),
        KeyCode::E => letter('e', 'E'),
        KeyCode::F => letter('f', 'F'),
        KeyCode::G => letter('g', 'G'),
        KeyCode::H => letter('h', 'H'),
        KeyCode::I => letter('i', 'I'),
        KeyCode::J => letter('j', 'J'),
        KeyCode::K => letter('k', 'K'),
        KeyCode::L => letter('l', 'L'),
        KeyCode::M => letter('m', 'M'),
        KeyCode::N => letter('n', 'N'),
        KeyCode::O => letter('o', 'O'),
        KeyCode::P => letter('p', 'P'),
        KeyCode::Q => letter('q', 'Q'),
        KeyCode::R => letter('r', 'R'),
        KeyCode::S => letter('s', 'S'),
        KeyCode::T => letter('t', 'T'),
        KeyCode::U => letter('u', 'U'),
        KeyCode::V => letter('v', 'V'),
        KeyCode::W => letter('w', 'W'),
        KeyCode::X => letter('x', 'X'),
        KeyCode::Y => letter('y', 'Y'),
        KeyCode::Z => letter('z', 'Z'),
        KeyCode::Digit0 => Some(if shift { ')' } else { '0' }),
        KeyCode::Digit1 => Some(if shift { '!' } else { '1' }),
        KeyCode::Digit2 => Some(if shift { '@' } else { '2' }),
        KeyCode::Digit3 => Some(if shift { '#' } else { '3' }),
        KeyCode::Digit4 => Some(if shift { '$' } else { '4' }),
        KeyCode::Digit5 => Some(if shift { '%' } else { '5' }),
        KeyCode::Digit6 => Some(if shift { '^' } else { '6' }),
        KeyCode::Digit7 => Some(if shift { '&' } else { '7' }),
        KeyCode::Digit8 => Some(if shift { '*' } else { '8' }),
        KeyCode::Digit9 => Some(if shift { '(' } else { '9' }),
        KeyCode::Space => Some(' '),
        KeyCode::Minus => Some(if shift { '_' } else { '-' }),
        KeyCode::Equal => Some(if shift { '+' } else { '=' }),
        KeyCode::LeftBracket => Some(if shift { '{' } else { '[' }),
        KeyCode::RightBracket => Some(if shift { '}' } else { ']' }),
        KeyCode::Backslash => Some(if shift { '|' } else { '\\' }),
        KeyCode::Semicolon => Some(if shift { ':' } else { ';' }),
        KeyCode::Apostrophe => Some(if shift { '"' } else { '\'' }),
        KeyCode::Backtick => Some(if shift { '~' } else { '`' }),
        KeyCode::Comma => Some(if shift { '<' } else { ',' }),
        KeyCode::Period => Some(if shift { '>' } else { '.' }),
        KeyCode::Slash => Some(if shift { '?' } else { '/' }),
        KeyCode::Tab => Some('\t'),
        KeyCode::Enter | KeyCode::KpEnter => Some('\n'),
        _ => None,
    }
}

/// Tick-driven typematic repeat for one held key.
#[derive(Clone, Copy, Debug)]
pub struct RepeatState {
    held: Option<KeyCode>,
    extended: bool,
    next_tick: u64,
    delay: u64,
    period: u64,
    enabled: bool,
}

impl Default for RepeatState {
    fn default() -> Self {
        Self::new(500, 33)
    }
}

impl RepeatState {
    /// Create a repeat engine with `delay` ticks before the first repeat and
    /// `period` ticks between repeats.
    pub const fn new(delay: u64, period: u64) -> Self {
        Self {
            held: None,
            extended: false,
            next_tick: 0,
            delay,
            period: if period == 0 { 1 } else { period },
            enabled: true,
        }
    }

    /// Enable or disable repeats (for example while a modifier is held).
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.held = None;
        }
    }

    /// Track one event. Only the most recently pressed key repeats.
    pub fn key(&mut self, event: &KeyEvent, now: u64) {
        match event.state {
            KeyState::Pressed => {
                self.held = Some(event.code);
                self.extended = event.extended;
                self.next_tick = now.saturating_add(self.delay);
            }
            KeyState::Released => {
                if self.held == Some(event.code) {
                    self.held = None;
                }
            }
        }
    }

    /// Return a repeat event when one is due at `now`.
    pub fn poll(&mut self, now: u64) -> Option<KeyEvent> {
        if !self.enabled {
            return None;
        }
        let code = self.held?;
        if now < self.next_tick {
            return None;
        }
        // If the caller was delayed, do not accumulate a burst of repeats.
        self.next_tick = now.saturating_add(self.period);
        Some(KeyEvent {
            code,
            state: KeyState::Pressed,
            extended: self.extended,
        })
    }

    /// The currently repeating key, if any.
    pub const fn held(&self) -> Option<KeyCode> {
        self.held
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(bytes: &[u8]) -> std::vec::Vec<KeyEvent> {
        let mut decoder = ScancodeDecoder::new();
        bytes
            .iter()
            .filter_map(|byte| decoder.push(*byte))
            .collect()
    }

    #[test]
    fn make_and_break_codes_decode() {
        assert_eq!(decode(&[0x1C]), std::vec![KeyEvent::pressed(KeyCode::A)]);
        assert_eq!(
            decode(&[0xF0, 0x1C]),
            std::vec![KeyEvent::released(KeyCode::A)]
        );
        assert_eq!(decode(&[0x32]), std::vec![KeyEvent::pressed(KeyCode::B)]);
    }

    #[test]
    fn e0_prefix_selects_the_extended_form() {
        let up = decode(&[0xE0, 0x75]);
        assert_eq!(up.len(), 1);
        assert_eq!(up[0].code, KeyCode::ArrowUp);
        assert!(up[0].extended);
        assert!(up[0].is_press());

        let release = decode(&[0xE0, 0xF0, 0x75]);
        assert_eq!(
            release,
            std::vec![KeyEvent {
                code: KeyCode::ArrowUp,
                state: KeyState::Released,
                extended: true,
            }]
        );

        assert_eq!(
            decode(&[0xE0, 0x5A]),
            std::vec![KeyEvent {
                code: KeyCode::KpEnter,
                state: KeyState::Pressed,
                extended: true,
            }]
        );
    }

    #[test]
    fn break_codes_do_not_emit_for_controller_replies() {
        assert!(decode(&[0xFA]).is_empty());
        assert!(decode(&[0xEE]).is_empty());
        assert!(decode(&[0xAA]).is_empty());
        assert!(decode(&[0x00]).is_empty());
    }

    #[test]
    fn pause_sequence_is_consumed_without_spurious_events() {
        let events = decode(&[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5]);
        assert!(events.is_empty());
        // A key after the pause still decodes.
        assert_eq!(
            decode(&[0xE1, 0x1D, 0x45, 0xE1, 0x9D, 0xC5, 0x1C]),
            std::vec![KeyEvent::pressed(KeyCode::A)]
        );
    }

    #[test]
    fn unknown_codes_are_ignored() {
        assert!(decode(&[0x00, 0xFF, 0x1C]).len() == 1);
        assert!(decode(&[0xE0, 0xFF]).is_empty());
    }

    #[test]
    fn modifiers_track_press_and_release() {
        let mut modifiers = Modifiers::default();
        assert!(modifiers.update(&KeyEvent::pressed(KeyCode::LeftShift)));
        assert!(modifiers.shift);
        assert!(modifiers.update(&KeyEvent::released(KeyCode::LeftShift)));
        assert!(!modifiers.shift);
        assert!(modifiers.update(&KeyEvent::pressed(KeyCode::CapsLock)));
        assert!(modifiers.caps_lock);
        assert!(modifiers.update(&KeyEvent::pressed(KeyCode::CapsLock)));
        assert!(!modifiers.caps_lock);
        assert!(!modifiers.update(&KeyEvent::pressed(KeyCode::A)));
    }

    #[test]
    fn us_layout_honours_shift_and_caps_lock() {
        let mut modifiers = Modifiers::default();
        assert_eq!(character(KeyCode::A, &modifiers), Some('a'));
        modifiers.shift = true;
        assert_eq!(character(KeyCode::A, &modifiers), Some('A'));
        assert_eq!(character(KeyCode::Digit1, &modifiers), Some('!'));
        assert_eq!(character(KeyCode::Minus, &modifiers), Some('_'));
        assert_eq!(character(KeyCode::Slash, &modifiers), Some('?'));
        modifiers.shift = false;
        modifiers.caps_lock = true;
        assert_eq!(character(KeyCode::A, &modifiers), Some('A'));
        assert_eq!(character(KeyCode::Digit1, &modifiers), Some('1'));
        modifiers.shift = true;
        assert_eq!(character(KeyCode::A, &modifiers), Some('a'));
        assert_eq!(character(KeyCode::Escape, &modifiers), None);
    }

    #[test]
    fn repeat_waits_for_the_delay_then_fires_on_period() {
        let mut repeat = RepeatState::new(10, 2);
        repeat.key(&KeyEvent::pressed(KeyCode::A), 100);
        assert_eq!(repeat.held(), Some(KeyCode::A));
        assert!(repeat.poll(109).is_none());
        assert_eq!(repeat.poll(110).map(|e| e.code), Some(KeyCode::A));
        assert!(repeat.poll(111).is_none());
        assert_eq!(repeat.poll(112).map(|e| e.code), Some(KeyCode::A));
        repeat.key(&KeyEvent::released(KeyCode::A), 113);
        assert!(repeat.poll(200).is_none());
    }

    #[test]
    fn repeat_is_disabled_without_leaking_a_held_key() {
        let mut repeat = RepeatState::new(1, 1);
        repeat.key(&KeyEvent::pressed(KeyCode::A), 0);
        repeat.set_enabled(false);
        assert!(repeat.poll(100).is_none());
        repeat.set_enabled(true);
        assert!(repeat.poll(100).is_none());
    }

    #[test]
    fn a_late_caller_does_not_receive_a_repeat_burst() {
        let mut repeat = RepeatState::new(10, 3);
        repeat.key(&KeyEvent::pressed(KeyCode::A), 0);
        assert!(repeat.poll(100).is_some());
        assert!(repeat.poll(100).is_none());
        assert!(repeat.poll(101).is_none());
        assert!(repeat.poll(103).is_some());
    }
}
