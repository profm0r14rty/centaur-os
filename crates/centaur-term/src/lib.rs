#![deny(missing_docs)]
//! Terminal input handling for the framebuffer console.
//!
//! The console receives UTF-8 text from the logger and from kernel code. This
//! crate turns that text stream into printing/control events and implements the
//! small ANSI SGR subset the console understands: reset, bold/normal intensity,
//! the eight basic colours, the eight bright colours, and default foreground
//! and background.
//!
//! Keeping the parser here (instead of in the kernel) makes it host-testable
//! and keeps the framebuffer driver focused on pixels.

#![no_std]

#[cfg(test)]
extern crate std;

/// The 16-colour VGA-like palette as `0x00RRGGBB` values.
///
/// The framebuffer driver scales each channel to the hardware's colour masks,
/// so the same palette works regardless of the RGB bit layout.
pub const PALETTE: [u32; 16] = [
    0x0000_0000, // black
    0x00AA_0000, // red
    0x0000_AA00, // green
    0x00AA_5500, // yellow
    0x0000_00AA, // blue
    0x00AA_00AA, // magenta
    0x0000_AAAA, // cyan
    0x00AA_AAAA, // light grey
    0x0055_5555, // dark grey
    0x00FF_5555, // bright red
    0x0055_FF55, // bright green
    0x00FF_FF55, // bright yellow
    0x0055_55FF, // bright blue
    0x00FF_55FF, // bright magenta
    0x0055_FFFF, // bright cyan
    0x00FF_FFFF, // white
];

/// A terminal colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Color {
    /// Use the console's default colour for this slot.
    #[default]
    Default,
    /// Palette index 0.
    Black,
    /// Palette index 1.
    Red,
    /// Palette index 2.
    Green,
    /// Palette index 3.
    Yellow,
    /// Palette index 4.
    Blue,
    /// Palette index 5.
    Magenta,
    /// Palette index 6.
    Cyan,
    /// Palette index 7.
    White,
    /// Palette index 8.
    BrightBlack,
    /// Palette index 9.
    BrightRed,
    /// Palette index 10.
    BrightGreen,
    /// Palette index 11.
    BrightYellow,
    /// Palette index 12.
    BrightBlue,
    /// Palette index 13.
    BrightMagenta,
    /// Palette index 14.
    BrightCyan,
    /// Palette index 15.
    BrightWhite,
}

impl Color {
    /// Resolve to a [`PALETTE`] index, or `None` for [`Color::Default`].
    pub const fn palette_index(self) -> Option<usize> {
        match self {
            Color::Default => None,
            Color::Black => Some(0),
            Color::Red => Some(1),
            Color::Green => Some(2),
            Color::Yellow => Some(3),
            Color::Blue => Some(4),
            Color::Magenta => Some(5),
            Color::Cyan => Some(6),
            Color::White => Some(7),
            Color::BrightBlack => Some(8),
            Color::BrightRed => Some(9),
            Color::BrightGreen => Some(10),
            Color::BrightYellow => Some(11),
            Color::BrightBlue => Some(12),
            Color::BrightMagenta => Some(13),
            Color::BrightCyan => Some(14),
            Color::BrightWhite => Some(15),
        }
    }

    /// Build a basic (non-bright) colour from an index in `0..8`.
    pub const fn basic(index: u8) -> Option<Self> {
        Some(match index {
            0 => Color::Black,
            1 => Color::Red,
            2 => Color::Green,
            3 => Color::Yellow,
            4 => Color::Blue,
            5 => Color::Magenta,
            6 => Color::Cyan,
            7 => Color::White,
            _ => return None,
        })
    }

    /// Build a bright colour from an index in `0..8`.
    pub const fn bright(index: u8) -> Option<Self> {
        Some(match index {
            0 => Color::BrightBlack,
            1 => Color::BrightRed,
            2 => Color::BrightGreen,
            3 => Color::BrightYellow,
            4 => Color::BrightBlue,
            5 => Color::BrightMagenta,
            6 => Color::BrightCyan,
            7 => Color::BrightWhite,
            _ => return None,
        })
    }
}

/// Current text attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Style {
    /// Foreground colour.
    pub fg: Color,
    /// Background colour.
    pub bg: Color,
    /// Bold/bright intensity selected by SGR 1.
    pub bold: bool,
}

/// C0 control characters understood by the console.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    /// Bell; ignored by the console.
    Bell,
    /// Move the cursor one cell left and erase that cell.
    Backspace,
    /// Advance to the next multiple-of-eight column.
    Tab,
    /// Move to the start of the next row.
    LineFeed,
    /// Move to the first column of the current row.
    CarriageReturn,
    /// Another C0 control; ignored.
    Other(u8),
}

/// One event produced by [`Parser::feed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// Draw a printable character at the cursor.
    Print(char),
    /// Execute a control function.
    Control(Control),
    /// Apply a new text style.
    Style(Style),
}

/// Maximum number of numeric SGR parameters retained per sequence.
const MAX_PARAMS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
}

/// Incremental ANSI parser.
pub struct Parser {
    state: State,
    params: [u16; MAX_PARAMS],
    param_count: usize,
    current: u16,
    have_digit: bool,
    style: Style,
}

impl Default for Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Parser {
    /// Create a parser in the ground state with default attributes.
    pub const fn new() -> Self {
        Self {
            state: State::Ground,
            params: [0; MAX_PARAMS],
            param_count: 0,
            current: 0,
            have_digit: false,
            style: Style {
                fg: Color::Default,
                bg: Color::Default,
                bold: false,
            },
        }
    }

    /// Return the current text attributes.
    pub fn style(&self) -> Style {
        self.style
    }

    /// Feed one character and return the resulting event, if any.
    pub fn feed(&mut self, ch: char) -> Option<Event> {
        match self.state {
            State::Ground => self.feed_ground(ch),
            State::Escape => {
                self.state = if ch == '[' {
                    self.reset_params();
                    State::Csi
                } else if ch == '\x1b' {
                    State::Escape
                } else {
                    State::Ground
                };
                None
            }
            State::Csi => self.feed_csi(ch),
        }
    }

    fn feed_ground(&mut self, ch: char) -> Option<Event> {
        match ch {
            '\x1b' => {
                self.state = State::Escape;
                None
            }
            '\x07' => Some(Event::Control(Control::Bell)),
            '\x08' => Some(Event::Control(Control::Backspace)),
            '\t' => Some(Event::Control(Control::Tab)),
            '\n' => Some(Event::Control(Control::LineFeed)),
            '\r' => Some(Event::Control(Control::CarriageReturn)),
            c if (c as u32) < 0x20 || c == '\x7f' => Some(Event::Control(Control::Other(c as u8))),
            c => Some(Event::Print(c)),
        }
    }

    fn feed_csi(&mut self, ch: char) -> Option<Event> {
        match ch {
            '0'..='9' => {
                let digit = u16::from(ch as u8 - b'0');
                self.current = self.current.saturating_mul(10).saturating_add(digit);
                self.have_digit = true;
                None
            }
            ';' => {
                self.push_param();
                None
            }
            'm' => {
                self.push_param();
                self.apply_sgr();
                self.state = State::Ground;
                Some(Event::Style(self.style))
            }
            c if (0x40..=0x7e).contains(&(c as u32)) => {
                // Some other CSI final byte; consume the sequence and ignore
                // it rather than leaking the bytes to the screen.
                self.state = State::Ground;
                None
            }
            _ => None,
        }
    }

    fn reset_params(&mut self) {
        self.param_count = 0;
        self.current = 0;
        self.have_digit = false;
    }

    fn push_param(&mut self) {
        if self.param_count < MAX_PARAMS {
            self.params[self.param_count] = if self.have_digit { self.current } else { 0 };
            self.param_count += 1;
        }
        self.current = 0;
        self.have_digit = false;
    }

    fn apply_sgr(&mut self) {
        // An empty sequence (`ESC [ m`) is equivalent to a single zero.
        if self.param_count == 0 {
            self.style = Style::default();
            return;
        }
        for index in 0..self.param_count {
            match self.params[index] {
                0 => self.style = Style::default(),
                1 => self.style.bold = true,
                22 => self.style.bold = false,
                30..=37 => {
                    if let Some(color) = Color::basic((self.params[index] - 30) as u8) {
                        self.style.fg = color;
                    }
                }
                39 => self.style.fg = Color::Default,
                40..=47 => {
                    if let Some(color) = Color::basic((self.params[index] - 40) as u8) {
                        self.style.bg = color;
                    }
                }
                49 => self.style.bg = Color::Default,
                90..=97 => {
                    if let Some(color) = Color::bright((self.params[index] - 90) as u8) {
                        self.style.fg = color;
                    }
                }
                100..=107 => {
                    if let Some(color) = Color::bright((self.params[index] - 100) as u8) {
                        self.style.bg = color;
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Color, Control, Event, Parser, Style, PALETTE};

    fn events(parser: &mut Parser, text: &str) -> std::vec::Vec<Event> {
        let mut out = std::vec::Vec::new();
        for ch in text.chars() {
            if let Some(event) = parser.feed(ch) {
                out.push(event);
            }
        }
        out
    }

    #[test]
    fn plain_text_prints_characters() {
        let mut parser = Parser::new();
        assert_eq!(
            events(&mut parser, "hi"),
            std::vec![Event::Print('h'), Event::Print('i')]
        );
    }

    #[test]
    fn newline_and_tab_are_control_events() {
        let mut parser = Parser::new();
        assert_eq!(
            events(&mut parser, "\n\t"),
            std::vec![
                Event::Control(Control::LineFeed),
                Event::Control(Control::Tab)
            ]
        );
    }

    #[test]
    fn parses_bold_foreground_and_background() {
        let mut parser = Parser::new();
        let out = events(&mut parser, "\x1b[1;31;44m");
        assert_eq!(
            out,
            std::vec![Event::Style(Style {
                fg: Color::Red,
                bg: Color::Blue,
                bold: true,
            })]
        );
    }

    #[test]
    fn reset_restores_defaults() {
        let mut parser = Parser::new();
        events(&mut parser, "\x1b[1;31;44m");
        let out = events(&mut parser, "\x1b[0m");
        assert_eq!(out, std::vec![Event::Style(Style::default())]);
    }

    #[test]
    fn parses_bright_colours() {
        let mut parser = Parser::new();
        let out = events(&mut parser, "\x1b[91;104m");
        assert_eq!(
            out,
            std::vec![Event::Style(Style {
                fg: Color::BrightRed,
                bg: Color::BrightBlue,
                bold: false,
            })]
        );
    }

    #[test]
    fn parses_default_colour_resets() {
        let mut parser = Parser::new();
        events(&mut parser, "\x1b[31;44m");
        let out = events(&mut parser, "\x1b[39;49m");
        assert_eq!(
            out,
            std::vec![Event::Style(Style {
                fg: Color::Default,
                bg: Color::Default,
                bold: false,
            })]
        );
    }

    #[test]
    fn unsupported_sgr_codes_are_ignored() {
        let mut parser = Parser::new();
        events(&mut parser, "\x1b[33m");
        let out = events(&mut parser, "\x1b[38;5;196m");
        assert_eq!(
            out,
            std::vec![Event::Style(Style {
                fg: Color::Yellow,
                bg: Color::Default,
                bold: false,
            })]
        );
    }

    #[test]
    fn incomplete_or_unknown_escape_sequences_are_consumed() {
        let mut parser = Parser::new();
        assert!(events(&mut parser, "\x1bX").is_empty());
        assert!(events(&mut parser, "\x1b[?25h").is_empty());
        assert_eq!(events(&mut parser, "A"), std::vec![Event::Print('A')]);
    }

    #[test]
    fn palette_has_sixteen_entries() {
        assert_eq!(PALETTE.len(), 16);
        assert_eq!(PALETTE[0], 0x0000_0000);
        assert_eq!(PALETTE[15], 0x00FF_FFFF);
    }
}
