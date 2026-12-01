//! Framebuffer text console.
//!
//! The console renders a PSF font into Limine's linear framebuffer. It does not
//! assume a particular channel order: the RGB masks reported by the firmware
//! are validated and used to encode every pixel. Scrolling moves whole rows
//! with `ptr::copy` instead of redrawing the screen pixel by pixel.
//!
//! The cursor is drawn by saving the pixels underneath it and restoring them
//! when the cursor moves. This keeps the implementation stateless with respect
//! to previously printed characters.

use core::fmt;

use centaur_font::{Font, FontError};
use centaur_term::{Control, Event, Parser, Style, PALETTE};
use limine::framebuffer::Framebuffer;

/// The embedded console font.
static FONT_BYTES: &[u8] = include_bytes!("../../assets/font.psf");

/// Largest glyph cell the cursor save buffer supports.
const MAX_CELL_PIXELS: usize = 32 * 32;
/// Tab stop width in character cells.
const TAB_WIDTH: usize = 8;
/// Default foreground palette index (light grey).
const DEFAULT_FG: usize = 7;
/// Default background palette index (black).
const DEFAULT_BG: usize = 0;
/// Cursor colour (light grey).
const CURSOR_COLOR: u32 = 0x00AA_AAAA;
/// Cursor thickness in pixels.
const CURSOR_ROWS: usize = 2;

/// Reasons the framebuffer could not be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FbError {
    /// The framebuffer did not report 32 bits per pixel.
    UnsupportedBpp,
    /// The pitch is smaller than a row or not pixel-aligned.
    BadPitch,
    /// The RGB channel masks are missing or overlap.
    BadMasks,
    /// The geometry is zero or overflows when multiplied out.
    BadGeometry,
    /// The embedded font is invalid or too large for the cursor buffer.
    BadFont(FontError),
}

impl FbError {
    /// Human-readable description for early serial diagnostics.
    pub const fn message(self) -> &'static str {
        match self {
            FbError::UnsupportedBpp => "framebuffer is not 32 bpp",
            FbError::BadPitch => "framebuffer pitch is invalid",
            FbError::BadMasks => "framebuffer RGB masks are invalid",
            FbError::BadGeometry => "framebuffer geometry is invalid",
            FbError::BadFont(_) => "embedded console font is invalid",
        }
    }
}

/// A text console backed by Limine's linear framebuffer.
pub struct FbConsole {
    base: usize,
    width: usize,
    height: usize,
    pitch_pixels: usize,
    red_shift: u8,
    red_size: u8,
    green_shift: u8,
    green_size: u8,
    blue_shift: u8,
    blue_size: u8,
    font: Font<'static>,
    cols: usize,
    rows: usize,
    col: usize,
    row: usize,
    style: Style,
    parser: Parser,
    cursor_saved: bool,
    saved: [u32; MAX_CELL_PIXELS],
    /// Glyph enlargement for the photo-readable log mode (1 or 2).
    scale: usize,
    /// Force white-on-black regardless of ANSI colours.
    photo: bool,
}

impl FbConsole {
    /// Validate a Limine framebuffer and create a cleared console on it.
    ///
    /// # Errors
    ///
    /// Returns [`FbError`] when the pixel format, geometry, or embedded font is
    /// unusable. The caller should fall back to serial-only output.
    pub fn from_limine(fb: &Framebuffer) -> Result<Self, FbError> {
        Self::from_limine_at(fb, None)
    }

    /// Validate a Limine framebuffer and create a console at `base`.
    ///
    /// `base` overrides the address in Limine's response, which lets the kernel
    /// render through its own write-combining mapping instead of the HHDM alias.
    pub fn from_limine_at(fb: &Framebuffer, base: Option<usize>) -> Result<Self, FbError> {
        if fb.bpp != 32 {
            return Err(FbError::UnsupportedBpp);
        }
        let width = usize::try_from(fb.width).map_err(|_| FbError::BadGeometry)?;
        let height = usize::try_from(fb.height).map_err(|_| FbError::BadGeometry)?;
        let pitch = usize::try_from(fb.pitch).map_err(|_| FbError::BadPitch)?;
        let row_bytes = width.checked_mul(4).ok_or(FbError::BadGeometry)?;
        if width == 0 || height == 0 || pitch % 4 != 0 || pitch < row_bytes {
            return Err(FbError::BadPitch);
        }
        let base = base.unwrap_or(fb.address() as usize);
        if base == 0 || base % 4 != 0 {
            return Err(FbError::BadGeometry);
        }
        let red_mask = validate_mask(fb.red_mask_size, fb.red_mask_shift)?;
        let green_mask = validate_mask(fb.green_mask_size, fb.green_mask_shift)?;
        let blue_mask = validate_mask(fb.blue_mask_size, fb.blue_mask_shift)?;
        if red_mask & green_mask != 0 || red_mask & blue_mask != 0 || green_mask & blue_mask != 0 {
            return Err(FbError::BadMasks);
        }

        let font = Font::parse(FONT_BYTES).map_err(FbError::BadFont)?;
        if font.width() == 0
            || font.height() == 0
            || font.width() > 32
            || font.height() > 32
            || font.width() * font.height() > MAX_CELL_PIXELS
        {
            return Err(FbError::BadFont(FontError::BadHeader));
        }
        let cols = width / font.width();
        let rows = height / font.height();
        if cols == 0 || rows == 0 {
            return Err(FbError::BadGeometry);
        }

        let mut console = Self {
            base,
            width,
            height,
            pitch_pixels: pitch / 4,
            red_shift: fb.red_mask_shift,
            red_size: fb.red_mask_size,
            green_shift: fb.green_mask_shift,
            green_size: fb.green_mask_size,
            blue_shift: fb.blue_mask_shift,
            blue_size: fb.blue_mask_size,
            font,
            cols,
            rows,
            col: 0,
            row: 0,
            style: Style::default(),
            parser: Parser::new(),
            cursor_saved: false,
            saved: [0; MAX_CELL_PIXELS],
            scale: 1,
            photo: false,
        };
        console.clear();
        console.draw_cursor();
        Ok(console)
    }

    /// Number of character columns.
    pub fn cols(&self) -> usize {
        self.cols
    }

    /// Number of character rows.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Framebuffer width in pixels.
    pub fn width(&self) -> usize {
        self.width
    }

    /// Framebuffer height in pixels.
    pub fn height(&self) -> usize {
        self.height
    }

    /// Set the glyph scale (1 or 2) and re-flow the screen.
    ///
    /// The photo mode uses scale 2 so a phone camera can resolve the log. The
    /// cursor save buffer is sized for the largest supported cell.
    pub fn set_scale(&mut self, scale: usize) {
        let scale = scale.clamp(1, 2);
        if scale == self.scale {
            return;
        }
        self.scale = scale;
        let cell_width = self.cell_width();
        let cell_height = self.cell_height();
        if cell_width == 0 || cell_height == 0 {
            return;
        }
        self.cols = self.width / cell_width;
        self.rows = self.height / cell_height;
        self.col = 0;
        self.row = 0;
        self.cursor_saved = false;
        self.clear();
    }

    /// Force a white-on-black palette so a photograph has maximum contrast.
    pub fn set_photo(&mut self, photo: bool) {
        self.photo = photo;
        self.cursor_saved = false;
        self.clear();
    }

    /// Reset terminal state after another renderer owned the framebuffer.
    ///
    /// `clear` paints the console background and draws the cursor. The panic
    /// path passes `false` so it can keep the red/dark backdrop the splash
    /// already painted. Parsing state is always reset so a truncated ANSI
    /// sequence cannot leak into the first visible line.
    pub fn reset_view(&mut self, clear: bool) {
        self.parser = Parser::new();
        self.style = Style::default();
        self.col = 0;
        self.row = 0;
        self.cursor_saved = false;
        if clear {
            self.clear();
            self.draw_cursor();
        }
    }

    fn cell_width(&self) -> usize {
        self.font.width() * self.scale
    }

    fn cell_height(&self) -> usize {
        self.font.height() * self.scale
    }

    /// Write a string, interpreting ANSI SGR sequences and control characters.
    pub fn write_str(&mut self, text: &str) {
        for ch in text.chars() {
            if let Some(event) = self.parser.feed(ch) {
                self.erase_cursor();
                match event {
                    Event::Print(ch) => self.print_char(ch),
                    Event::Control(control) => self.handle_control(control),
                    Event::Style(style) => self.style = style,
                }
                self.draw_cursor();
            }
        }
    }

    fn handle_control(&mut self, control: Control) {
        match control {
            Control::Bell | Control::Other(_) => {}
            Control::Backspace => self.backspace(),
            Control::Tab => self.tab(),
            Control::LineFeed => self.newline(),
            Control::CarriageReturn => self.col = 0,
        }
    }

    fn print_char(&mut self, ch: char) {
        if self.col >= self.cols {
            self.col = 0;
            self.newline();
        }
        let index = self
            .font
            .glyph_index_for(ch)
            .or_else(|| self.font.ascii_glyph(b'?'))
            .unwrap_or(0);
        let x = self.col * self.cell_width();
        let y = self.row * self.cell_height();
        let (fg, bg) = self.colors();
        self.blit_glyph(index, x, y, fg, bg);
        self.col += 1;
        if self.col >= self.cols {
            self.col = 0;
            self.newline();
        }
    }

    fn backspace(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.cols - 1;
        } else {
            return;
        }
        let (_, bg) = self.colors();
        let x = self.col * self.cell_width();
        let y = self.row * self.cell_height();
        self.fill_rect(x, y, self.cell_width(), self.cell_height(), bg);
    }

    fn tab(&mut self) {
        let target = ((self.col / TAB_WIDTH) + 1) * TAB_WIDTH;
        let target = target.min(self.cols);
        if target > self.col {
            let (_, bg) = self.colors();
            let x = self.col * self.cell_width();
            let y = self.row * self.cell_height();
            let width = (target - self.col) * self.cell_width();
            self.fill_rect(x, y, width, self.cell_height(), bg);
            self.col = target;
        }
        if self.col >= self.cols {
            self.col = 0;
            self.newline();
        }
    }

    fn newline(&mut self) {
        // Treat LF as CRLF. Rust's `writeln!` emits only `\n`, and a console
        // that kept the old column would stair-step every log line.
        self.col = 0;
        self.row += 1;
        if self.row >= self.rows {
            self.scroll_up(1);
            self.row = self.rows - 1;
        }
    }

    /// Scroll the framebuffer up by `rows` text rows.
    ///
    /// The visible pixel data is moved with a single overlapping copy; only the
    /// newly exposed rows at the bottom are painted.
    fn scroll_up(&mut self, rows: usize) {
        let shift = rows.saturating_mul(self.cell_height());
        if shift >= self.height {
            self.clear();
            return;
        }
        let shift_pixels = shift * self.pitch_pixels;
        let total_pixels = self.height * self.pitch_pixels;
        let move_pixels = total_pixels - shift_pixels;
        let src = (self.base + shift_pixels * 4) as *const u32;
        let dst = self.base as *mut u32;
        // SAFETY: `base` points at a framebuffer of at least
        // `height * pitch` bytes, which was validated in `from_limine`.
        // `src + move_pixels` and `dst + move_pixels` stay within that range,
        // and `ptr::copy` handles the overlap.
        unsafe {
            core::ptr::copy(src, dst, move_pixels);
        }
        let (_, bg) = self.colors();
        self.fill_rect(0, self.height - shift, self.width, shift, bg);
    }

    fn clear(&mut self) {
        let (_, bg) = self.colors();
        self.fill_rect(0, 0, self.width, self.height, bg);
    }

    /// Resolve the current style into encoded foreground/background pixels.
    fn colors(&self) -> (u32, u32) {
        if self.photo {
            return (self.encode(PALETTE[15]), self.encode(PALETTE[0]));
        }
        let mut fg_index = self.style.fg.palette_index().unwrap_or(DEFAULT_FG);
        if self.style.bold {
            fg_index = if fg_index < 8 { fg_index + 8 } else { fg_index };
        }
        let bg_index = self.style.bg.palette_index().unwrap_or(DEFAULT_BG);
        (
            self.encode(PALETTE[fg_index]),
            self.encode(PALETTE[bg_index]),
        )
    }

    /// Scale an 8-bit-per-channel colour into the hardware's masks.
    fn encode(&self, rgb: u32) -> u32 {
        let red = scale_channel((rgb >> 16) & 0xFF, self.red_size) << self.red_shift;
        let green = scale_channel((rgb >> 8) & 0xFF, self.green_size) << self.green_shift;
        let blue = scale_channel(rgb & 0xFF, self.blue_size) << self.blue_shift;
        red | green | blue
    }

    fn blit_glyph(&mut self, index: usize, x: usize, y: usize, fg: u32, bg: u32) {
        let glyph_width = self.font.width();
        let glyph_height = self.font.height();
        let stride = self.font.stride();
        let Some(glyph) = self.font.glyph(index) else {
            return;
        };
        for gy in 0..glyph_height {
            let row_start = gy * stride;
            let Some(row) = glyph.get(row_start..row_start + stride) else {
                break;
            };
            for gx in 0..glyph_width {
                let byte = row[gx / 8];
                let lit = byte & (0x80 >> (gx % 8)) != 0;
                self.put_pixel(x + gx, y + gy, if lit { fg } else { bg });
            }
        }
    }

    fn fill_rect(&mut self, x: usize, y: usize, width: usize, height: usize, color: u32) {
        for dy in 0..height {
            for dx in 0..width {
                self.put_pixel(x + dx, y + dy, color);
            }
        }
    }

    fn put_pixel(&mut self, x: usize, y: usize, color: u32) {
        if x >= self.width || y >= self.height {
            return;
        }
        let offset = y * self.pitch_pixels + x;
        let address = (self.base + offset * 4) as *mut u32;
        // SAFETY: the bounds check above keeps `address` inside the
        // framebuffer region validated in `from_limine`. The framebuffer is
        // memory-mapped I/O, so the write is volatile.
        unsafe {
            core::ptr::write_volatile(address, color);
        }
    }

    fn draw_cursor(&mut self) {
        if self.cursor_saved {
            return;
        }
        let cell_width = self.cell_width();
        let cell_height = self.cell_height();
        let x = self.col * cell_width;
        let y = self.row * cell_height;
        if x + cell_width > self.width || y + cell_height > self.height {
            return;
        }
        for dy in 0..cell_height {
            for dx in 0..cell_width {
                let index = dy * cell_width + dx;
                let offset = (y + dy) * self.pitch_pixels + (x + dx);
                let address = (self.base + offset * 4) as *const u32;
                // SAFETY: the bounds check above keeps `address` inside the
                // validated framebuffer region. Volatile because it is MMIO.
                self.saved[index] = unsafe { core::ptr::read_volatile(address) };
            }
        }
        self.cursor_saved = true;
        let thickness = (CURSOR_ROWS * self.scale).min(cell_height);
        self.fill_rect(
            x,
            y + cell_height - thickness,
            cell_width,
            thickness,
            self.encode(CURSOR_COLOR),
        );
    }

    fn erase_cursor(&mut self) {
        if !self.cursor_saved {
            return;
        }
        let cell_width = self.cell_width();
        let cell_height = self.cell_height();
        let x = self.col * cell_width;
        let y = self.row * cell_height;
        if x + cell_width > self.width || y + cell_height > self.height {
            self.cursor_saved = false;
            return;
        }
        for dy in 0..cell_height {
            for dx in 0..cell_width {
                let index = dy * cell_width + dx;
                let offset = (y + dy) * self.pitch_pixels + (x + dx);
                let address = (self.base + offset * 4) as *mut u32;
                // SAFETY: same reasoning as in `draw_cursor`; this restores the
                // pixels that were saved before the cursor was painted.
                unsafe {
                    core::ptr::write_volatile(address, self.saved[index]);
                }
            }
        }
        self.cursor_saved = false;
    }
}

impl fmt::Write for FbConsole {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_str(s);
        Ok(())
    }
}

/// Validate one RGB mask: non-zero size, shift inside a `u32`, and no bits
/// outside the word. A zero-sized mask is rejected instead of guessing a
/// channel position, so the console never silently swaps red and blue.
///
/// Returns the mask as a 64-bit value so callers can check for overlap without
/// shift overflow.
fn validate_mask(size: u8, shift: u8) -> Result<u64, FbError> {
    if size == 0 || size > 8 {
        return Err(FbError::BadMasks);
    }
    let end = u32::from(shift) + u32::from(size);
    if end > 32 {
        return Err(FbError::BadMasks);
    }
    Ok(((1u64 << size) - 1) << shift)
}

/// Scale an 8-bit colour component to a mask of `size` bits.
fn scale_channel(component: u32, size: u8) -> u32 {
    if size >= 8 {
        component
    } else {
        let max = (1u32 << size) - 1;
        (component * max + 127) / 255
    }
}

#[cfg(test)]
mod tests {
    use super::{scale_channel, validate_mask};

    #[test]
    fn scaling_to_eight_bits_is_identity() {
        for value in 0..=255 {
            assert_eq!(scale_channel(value, 8), value);
        }
    }

    #[test]
    fn scaling_to_smaller_masks_rounds() {
        assert_eq!(scale_channel(0, 1), 0);
        assert_eq!(scale_channel(255, 1), 1);
        assert_eq!(scale_channel(128, 1), 1);
        assert_eq!(scale_channel(255, 4), 15);
        assert_eq!(scale_channel(0, 5), 0);
    }

    #[test]
    fn mask_validation_rejects_overflow() {
        assert!(validate_mask(8, 0).is_ok());
        assert!(validate_mask(8, 24).is_ok());
        assert!(validate_mask(0, 0).is_err());
        assert!(validate_mask(9, 0).is_err());
        assert!(validate_mask(8, 25).is_err());
    }

    #[test]
    fn channel_masks_do_not_overlap() {
        let red = validate_mask(8, 16).expect("red");
        let green = validate_mask(8, 8).expect("green");
        let blue = validate_mask(8, 0).expect("blue");
        assert_eq!(red & green, 0);
        assert_eq!(red & blue, 0);
        assert_eq!(green & blue, 0);
    }
}
