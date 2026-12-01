#![no_std]
#![forbid(unsafe_code)]
#![deny(missing_docs)]
//! Small, allocation-free graphics primitives for CentaurOS.
//!
//! The kernel draws its boot splash directly into Limine's linear framebuffer.
//! Everything that is not a volatile pixel store lives here so it can be tested
//! on the host: pixel-format validation, rectangle and gradient fills, alpha
//! blending, mask scaling, and a rounded progress bar.
//!
//! The crate never assumes a byte order or a colour layout. A [`PixelFormat`]
//! is built from the masks the firmware reports, and every surface stores
//! already-encoded pixels. All drawing operations clip against the surface, so
//! an out-of-range rectangle, mask, or progress value is a no-op rather than a
//! panic.

#[cfg(test)]
extern crate std;

pub mod scene;

use core::cmp;

/// An 8-bit-per-channel colour in `0x00RRGGBB` order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgb {
    /// Red channel.
    pub r: u8,
    /// Green channel.
    pub g: u8,
    /// Blue channel.
    pub b: u8,
}

impl Rgb {
    /// Black (`#000000`).
    pub const BLACK: Self = Self::new(0, 0, 0);
    /// White (`#FFFFFF`).
    pub const WHITE: Self = Self::new(0xFF, 0xFF, 0xFF);

    /// Build a colour from its components.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Build a colour from a `0x00RRGGBB` word.
    pub const fn from_hex(value: u32) -> Self {
        Self {
            r: ((value >> 16) & 0xFF) as u8,
            g: ((value >> 8) & 0xFF) as u8,
            b: (value & 0xFF) as u8,
        }
    }

    /// Pack the colour into a `0x00RRGGBB` word.
    pub const fn to_hex(self) -> u32 {
        ((self.r as u32) << 16) | ((self.g as u32) << 8) | self.b as u32
    }

    /// Linearly interpolate towards `other` by `step / count`.
    ///
    /// `count == 0` returns `self`. The result is rounded to the nearest
    /// integer, so a full walk from one colour to another visits both exactly.
    pub fn lerp(self, other: Self, step: u32, count: u32) -> Self {
        if count == 0 {
            return self;
        }
        let step = step.min(count);
        Self {
            r: lerp_channel(self.r, other.r, step, count),
            g: lerp_channel(self.g, other.g, step, count),
            b: lerp_channel(self.b, other.b, step, count),
        }
    }
}

fn lerp_channel(from: u8, to: u8, step: u32, count: u32) -> u8 {
    let from = u32::from(from);
    let to = u32::from(to);
    let delta = (to as i64 - from as i64) * i64::from(step);
    let rounded = if delta >= 0 {
        (delta + i64::from(count) / 2) / i64::from(count)
    } else {
        (delta - i64::from(count) / 2) / i64::from(count)
    };
    (from as i64 + rounded).clamp(0, 255) as u8
}

/// Reasons a graphics operation could not be completed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GfxError {
    /// A width, height, or scale was zero where at least one was required.
    ZeroSize,
    /// A multiplication overflowed the address-space-sized arithmetic.
    TooLarge,
    /// An alpha mask's backing slice does not contain `width * height` bytes.
    BadMaskLength,
    /// The supplied channel masks are missing, overlap, or leave the word.
    BadMasks,
    /// A scale factor of zero, or one that does not fit the integer type.
    BadScale,
    /// The caller-provided output buffer is too small.
    BufferTooSmall,
}

impl GfxError {
    /// A short description suitable for early serial diagnostics.
    pub const fn message(self) -> &'static str {
        match self {
            Self::ZeroSize => "graphics geometry is zero",
            Self::TooLarge => "graphics geometry overflows",
            Self::BadMaskLength => "alpha mask length does not match its size",
            Self::BadMasks => "framebuffer channel masks are invalid",
            Self::BadScale => "graphics scale is invalid",
            Self::BufferTooSmall => "graphics output buffer is too small",
        }
    }
}

/// One `u32`-per-pixel colour layout, derived from Limine's RGB masks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PixelFormat {
    red_shift: u8,
    red_size: u8,
    green_shift: u8,
    green_size: u8,
    blue_shift: u8,
    blue_size: u8,
}

impl PixelFormat {
    /// Validate four channel masks and build an encoder for them.
    ///
    /// A size of zero is rejected: guessing a missing channel would silently
    /// swap colours. Sizes above eight bits are rejected because every colour
    /// entry point in this crate is eight bits per channel. The three masks
    /// must not overlap and must fit inside a `u32`.
    pub const fn from_masks(
        red_shift: u8,
        red_size: u8,
        green_shift: u8,
        green_size: u8,
        blue_shift: u8,
        blue_size: u8,
    ) -> Result<Self, GfxError> {
        let red = match mask64(red_shift, red_size) {
            Some(mask) => mask,
            None => return Err(GfxError::BadMasks),
        };
        let green = match mask64(green_shift, green_size) {
            Some(mask) => mask,
            None => return Err(GfxError::BadMasks),
        };
        let blue = match mask64(blue_shift, blue_size) {
            Some(mask) => mask,
            None => return Err(GfxError::BadMasks),
        };
        if red & green != 0 || red & blue != 0 || green & blue != 0 {
            return Err(GfxError::BadMasks);
        }
        Ok(Self {
            red_shift,
            red_size,
            green_shift,
            green_size,
            blue_shift,
            blue_size,
        })
    }

    /// Encode an eight-bit-per-channel colour into this format.
    pub const fn encode(self, color: Rgb) -> u32 {
        (scale_channel(color.r, self.red_size) << self.red_shift)
            | (scale_channel(color.g, self.green_size) << self.green_shift)
            | (scale_channel(color.b, self.blue_size) << self.blue_shift)
    }

    /// Decode a hardware pixel back into eight-bit-per-channel form.
    ///
    /// This is used only when an alpha blend has to read the destination
    /// (the splash blends the mark over the background gradient).
    pub const fn decode(self, pixel: u32) -> Rgb {
        Rgb {
            r: unscale_channel(
                (pixel >> self.red_shift) & ((1 << self.red_size) - 1),
                self.red_size,
            ),
            g: unscale_channel(
                (pixel >> self.green_shift) & ((1 << self.green_size) - 1),
                self.green_size,
            ),
            b: unscale_channel(
                (pixel >> self.blue_shift) & ((1 << self.blue_size) - 1),
                self.blue_size,
            ),
        }
    }

    /// The red mask as a 64-bit value, for overlap diagnostics.
    pub const fn red_mask(self) -> u64 {
        ((1u64 << self.red_size) - 1) << self.red_shift
    }

    /// The green mask as a 64-bit value, for overlap diagnostics.
    pub const fn green_mask(self) -> u64 {
        ((1u64 << self.green_size) - 1) << self.green_shift
    }

    /// The blue mask as a 64-bit value, for overlap diagnostics.
    pub const fn blue_mask(self) -> u64 {
        ((1u64 << self.blue_size) - 1) << self.blue_shift
    }
}

const fn mask64(shift: u8, size: u8) -> Option<u64> {
    if size == 0 || size > 8 {
        return None;
    }
    let end = (shift as u32) + (size as u32);
    if end > 32 {
        return None;
    }
    Some(((1u64 << size) - 1) << shift)
}

const fn scale_channel(value: u8, size: u8) -> u32 {
    let value = value as u32;
    if size >= 8 {
        value
    } else {
        let max = (1u32 << size) - 1;
        (value * max + 127) / 255
    }
}

const fn unscale_channel(value: u32, size: u8) -> u8 {
    if size >= 8 {
        value as u8
    } else {
        let max = (1u32 << size) - 1;
        let divisor = if max == 0 { 1 } else { max };
        ((value * 255 + divisor / 2) / divisor) as u8
    }
}

/// A writable pixel surface.
///
/// Implementations must clip out-of-range coordinates. The kernel's surface
/// writes through a volatile pointer; the host tests use [`Canvas`]. Drawing
/// code in this crate checks bounds before calling either method, so a bug in
/// one surface cannot corrupt memory outside its own buffer.
pub trait Surface {
    /// Surface width in pixels.
    fn width(&self) -> u32;
    /// Surface height in pixels.
    fn height(&self) -> u32;
    /// Read the pixel at `(x, y)`, or black when out of range.
    fn get_pixel(&self, x: u32, y: u32) -> Rgb;
    /// Store a pixel at `(x, y)`, ignoring out-of-range coordinates.
    fn put_pixel(&mut self, x: u32, y: u32, color: Rgb);
}

/// A host-testable surface backed by an `Rgb` slice.
pub struct Canvas<'a> {
    width: u32,
    height: u32,
    stride: u32,
    pixels: &'a mut [Rgb],
}

impl<'a> Canvas<'a> {
    /// Wrap a slice as a surface.
    ///
    /// `pixels` must contain at least `stride * height` entries. `width` must
    /// not exceed `stride`.
    pub fn new(
        width: u32,
        height: u32,
        stride: u32,
        pixels: &'a mut [Rgb],
    ) -> Result<Self, GfxError> {
        if width == 0 || height == 0 || stride < width {
            return Err(GfxError::ZeroSize);
        }
        let needed = (stride as usize)
            .checked_mul(height as usize)
            .ok_or(GfxError::TooLarge)?;
        if pixels.len() < needed {
            return Err(GfxError::BufferTooSmall);
        }
        Ok(Self {
            width,
            height,
            stride,
            pixels,
        })
    }

    /// Consume the canvas and return the backing slice.
    pub fn into_pixels(self) -> &'a mut [Rgb] {
        self.pixels
    }
}

impl Surface for Canvas<'_> {
    fn width(&self) -> u32 {
        self.width
    }

    fn height(&self) -> u32 {
        self.height
    }

    fn get_pixel(&self, x: u32, y: u32) -> Rgb {
        if x >= self.width || y >= self.height {
            return Rgb::BLACK;
        }
        self.pixels[(y * self.stride + x) as usize]
    }

    fn put_pixel(&mut self, x: u32, y: u32, color: Rgb) {
        if x >= self.width || y >= self.height {
            return;
        }
        self.pixels[(y * self.stride + x) as usize] = color;
    }
}

/// An integer rectangle. Negative origins are allowed and clipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl Rect {
    /// Build a rectangle.
    pub const fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

struct Bounds {
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
}

fn clip(surface: &dyn Surface, rect: Rect) -> Option<Bounds> {
    if rect.width == 0 || rect.height == 0 {
        return None;
    }
    let x0 = i64::from(rect.x);
    let y0 = i64::from(rect.y);
    let x1 = x0.checked_add(i64::from(rect.width))?;
    let y1 = y0.checked_add(i64::from(rect.height))?;
    let x0 = cmp::max(x0, 0);
    let y0 = cmp::max(y0, 0);
    let x1 = cmp::min(x1, i64::from(surface.width()));
    let y1 = cmp::min(y1, i64::from(surface.height()));
    if x0 >= x1 || y0 >= y1 {
        return None;
    }
    Some(Bounds { x0, y0, x1, y1 })
}

/// Fill a rectangle with one colour.
pub fn fill_rect<S: Surface>(surface: &mut S, rect: Rect, color: Rgb) {
    let Some(bounds) = clip(surface, rect) else {
        return;
    };
    for y in bounds.y0..bounds.y1 {
        for x in bounds.x0..bounds.x1 {
            surface.put_pixel(x as u32, y as u32, color);
        }
    }
}

/// Fill a rectangle with a vertical gradient.
///
/// The colour is computed once per row and reused for every pixel in it, which
/// keeps the splash's full-screen background cheap.
pub fn fill_vertical_gradient<S: Surface>(surface: &mut S, rect: Rect, top: Rgb, bottom: Rgb) {
    let Some(bounds) = clip(surface, rect) else {
        return;
    };
    let height = bounds.y1 - bounds.y0;
    let last = (height - 1).max(0) as u32;
    for y in bounds.y0..bounds.y1 {
        let step = (y - bounds.y0) as u32;
        let color = if last == 0 {
            top
        } else {
            top.lerp(bottom, step, last)
        };
        for x in bounds.x0..bounds.x1 {
            surface.put_pixel(x as u32, y as u32, color);
        }
    }
}

/// Fill a circle with a radial gradient from `inner` (centre) to `outer` (rim).
///
/// `radius == 0` is a no-op.
pub fn fill_radial_gradient<S: Surface>(
    surface: &mut S,
    center_x: i32,
    center_y: i32,
    radius: u32,
    inner: Rgb,
    outer: Rgb,
) {
    if radius == 0 {
        return;
    }
    let radius = i64::from(radius);
    let rect = Rect::new(
        center_x.saturating_sub(radius as i32),
        center_y.saturating_sub(radius as i32),
        (radius as u32).saturating_mul(2),
        (radius as u32).saturating_mul(2),
    );
    let Some(bounds) = clip(surface, rect) else {
        return;
    };
    let r2 = (radius as i128) * (radius as i128);
    for y in bounds.y0..bounds.y1 {
        for x in bounds.x0..bounds.x1 {
            let dx = x as i128 - i128::from(center_x);
            let dy = y as i128 - i128::from(center_y);
            let distance = dx * dx + dy * dy;
            if distance <= r2 {
                let step = ((distance * 255) / r2) as u32;
                surface.put_pixel(x as u32, y as u32, inner.lerp(outer, step, 255));
            }
        }
    }
}

/// A borrowed, validated eight-bit alpha mask.
#[derive(Clone, Copy, Debug)]
pub struct AlphaMask<'a> {
    width: u32,
    height: u32,
    data: &'a [u8],
}

impl<'a> AlphaMask<'a> {
    /// Validate the dimensions against the backing slice.
    pub fn new(width: u32, height: u32, data: &'a [u8]) -> Result<Self, GfxError> {
        if width == 0 || height == 0 {
            return Err(GfxError::ZeroSize);
        }
        let needed = (width as usize)
            .checked_mul(height as usize)
            .ok_or(GfxError::TooLarge)?;
        if data.len() < needed {
            return Err(GfxError::BadMaskLength);
        }
        Ok(Self {
            width,
            height,
            data: &data[..needed],
        })
    }

    /// Mask width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Mask height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Alpha at `(x, y)`, or zero when out of range.
    pub fn alpha(&self, x: u32, y: u32) -> u8 {
        if x >= self.width || y >= self.height {
            return 0;
        }
        self.data[(y * self.width + x) as usize]
    }
}

/// Blend an alpha mask over the surface with one foreground colour.
pub fn blend_mask<S: Surface>(
    surface: &mut S,
    mask: AlphaMask<'_>,
    x: i32,
    y: i32,
    foreground: Rgb,
) {
    blend_mask_scaled(surface, mask, x, y, 1, foreground, foreground, 255);
}

/// Blend an alpha mask with a vertical foreground gradient and global opacity.
///
/// `scale` is an integer nearest-neighbour upscale (1, 2, 3, ...), so a 320
/// pixel mark can be drawn at 640 pixels without an intermediate allocation.
/// `opacity` scales every mask sample, which is how the splash fades in and
/// out. Out-of-range destinations are clipped.
// The geometry is clearer as explicit parameters than as a builder every caller
// would have to construct for one call.
#[allow(clippy::too_many_arguments)]
pub fn blend_mask_scaled<S: Surface>(
    surface: &mut S,
    mask: AlphaMask<'_>,
    x: i32,
    y: i32,
    scale: u32,
    top: Rgb,
    bottom: Rgb,
    opacity: u8,
) {
    if scale == 0 || opacity == 0 {
        return;
    }
    let Some(width) = mask.width.checked_mul(scale) else {
        return;
    };
    let Some(height) = mask.height.checked_mul(scale) else {
        return;
    };
    if width == 0 || height == 0 {
        return;
    }
    let Some(bounds) = clip(surface, Rect::new(x, y, width, height)) else {
        return;
    };
    let origin_x = i64::from(x);
    let origin_y = i64::from(y);
    let last_row = height.saturating_sub(1);
    for py in bounds.y0..bounds.y1 {
        let local_y = (py - origin_y) as u32;
        let source_y = local_y / scale;
        let color = if last_row == 0 {
            top
        } else {
            top.lerp(bottom, local_y.min(last_row), last_row)
        };
        for px in bounds.x0..bounds.x1 {
            let local_x = (px - origin_x) as u32;
            let source_x = local_x / scale;
            let alpha =
                (u32::from(mask.alpha(source_x, source_y)) * u32::from(opacity) + 127) / 255;
            if alpha == 0 {
                continue;
            }
            let background = surface.get_pixel(px as u32, py as u32);
            surface.put_pixel(px as u32, py as u32, blend(background, color, alpha as u8));
        }
    }
}

fn blend(background: Rgb, foreground: Rgb, alpha: u8) -> Rgb {
    if alpha == 255 {
        return foreground;
    }
    if alpha == 0 {
        return background;
    }
    let inverse = 255 - u32::from(alpha);
    let alpha = u32::from(alpha);
    Rgb {
        r: ((u32::from(background.r) * inverse + u32::from(foreground.r) * alpha + 127) / 255)
            as u8,
        g: ((u32::from(background.g) * inverse + u32::from(foreground.g) * alpha + 127) / 255)
            as u8,
        b: ((u32::from(background.b) * inverse + u32::from(foreground.b) * alpha + 127) / 255)
            as u8,
    }
}

/// Box-downscale an alpha mask by two in each direction.
///
/// The returned mask borrows `destination`. Zero-sized sources, or a
/// destination that is too small, return an error.
pub fn downscale_2x2<'a>(
    source: AlphaMask<'_>,
    destination: &'a mut [u8],
) -> Result<AlphaMask<'a>, GfxError> {
    let width = source.width / 2;
    let height = source.height / 2;
    if width == 0 || height == 0 {
        return Err(GfxError::ZeroSize);
    }
    let needed = (width as usize)
        .checked_mul(height as usize)
        .ok_or(GfxError::TooLarge)?;
    if destination.len() < needed {
        return Err(GfxError::BufferTooSmall);
    }
    for y in 0..height {
        for x in 0..width {
            let sx = x * 2;
            let sy = y * 2;
            let sum = u32::from(source.alpha(sx, sy))
                + u32::from(source.alpha(sx + 1, sy))
                + u32::from(source.alpha(sx, sy + 1))
                + u32::from(source.alpha(sx + 1, sy + 1));
            destination[(y * width + x) as usize] = ((sum + 2) / 4) as u8;
        }
    }
    AlphaMask::new(width, height, destination)
}

/// Integer-upscale an alpha mask by `factor`.
///
/// The returned mask borrows `destination`.
pub fn upscale_integer<'a>(
    source: AlphaMask<'_>,
    factor: u32,
    destination: &'a mut [u8],
) -> Result<AlphaMask<'a>, GfxError> {
    if factor == 0 {
        return Err(GfxError::BadScale);
    }
    let width = source.width.checked_mul(factor).ok_or(GfxError::TooLarge)?;
    let height = source
        .height
        .checked_mul(factor)
        .ok_or(GfxError::TooLarge)?;
    if width == 0 || height == 0 {
        return Err(GfxError::ZeroSize);
    }
    let needed = (width as usize)
        .checked_mul(height as usize)
        .ok_or(GfxError::TooLarge)?;
    if destination.len() < needed {
        return Err(GfxError::BufferTooSmall);
    }
    for y in 0..height {
        for x in 0..width {
            destination[(y * width + x) as usize] = source.alpha(x / factor, y / factor);
        }
    }
    AlphaMask::new(width, height, destination)
}

/// Draw a rounded progress bar.
///
/// The track is always a full rounded rectangle. The fill grows from the left;
/// a partial fill keeps its left corners round and ends square at the progress
/// edge. `filled` is clamped to `total`, and `total == 0` draws only the track.
pub fn draw_progress_bar<S: Surface>(
    surface: &mut S,
    rect: Rect,
    filled: u32,
    total: u32,
    radius: u32,
    track: Rgb,
    fill: Rgb,
) {
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    rounded_rect(surface, rect, radius, true, true, track);
    let filled = filled.min(total);
    if total == 0 || filled == 0 {
        return;
    }
    let width = ((u64::from(rect.width) * u64::from(filled)) / u64::from(total)) as u32;
    if width == 0 {
        return;
    }
    let full = width >= rect.width;
    let width = width.max(1);
    let fill_rect = Rect::new(rect.x, rect.y, width, rect.height);
    let radius = radius.min(width / 2);
    rounded_rect(surface, fill_rect, radius, true, full, fill);
}

fn rounded_rect<S: Surface>(
    surface: &mut S,
    rect: Rect,
    radius: u32,
    round_left: bool,
    round_right: bool,
    color: Rgb,
) {
    let Some(bounds) = clip(surface, rect) else {
        return;
    };
    let left = i64::from(rect.x);
    let top = i64::from(rect.y);
    let right = left + i64::from(rect.width);
    let bottom = top + i64::from(rect.height);
    let radius = i64::from(radius)
        .min((right - left) / 2)
        .min((bottom - top) / 2);
    for y in bounds.y0..bounds.y1 {
        for x in bounds.x0..bounds.x1 {
            if in_rounded_rect(
                x,
                y,
                left,
                top,
                right,
                bottom,
                radius,
                round_left,
                round_right,
            ) {
                surface.put_pixel(x as u32, y as u32, color);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)] // a rectangle and its four corner flags are clearer explicit
fn in_rounded_rect(
    x: i64,
    y: i64,
    left: i64,
    top: i64,
    right: i64,
    bottom: i64,
    radius: i64,
    round_left: bool,
    round_right: bool,
) -> bool {
    if x < left || x >= right || y < top || y >= bottom {
        return false;
    }
    if radius <= 0 {
        return true;
    }
    let left_corner = round_left && x < left + radius;
    let right_corner = round_right && x >= right - radius;
    if !left_corner && !right_corner {
        return true;
    }
    let corner_x = if left_corner {
        left + radius
    } else {
        right - radius - 1
    };
    let corner_y = if y < top + radius {
        top + radius
    } else if y >= bottom - radius {
        bottom - radius - 1
    } else {
        return true;
    };
    let dx = x - corner_x;
    let dy = y - corner_y;
    dx * dx + dy * dy <= radius * radius
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec;

    fn canvas(width: u32, height: u32) -> (std::vec::Vec<Rgb>, u32, u32) {
        (vec![Rgb::BLACK; (width * height) as usize], width, height)
    }

    #[test]
    fn pixel_format_encodes_rgb_and_bgr() {
        let rgb = PixelFormat::from_masks(16, 8, 8, 8, 0, 8).expect("rgb masks");
        assert_eq!(rgb.encode(Rgb::from_hex(0x12_34_56)), 0x12_34_56);

        let bgr = PixelFormat::from_masks(0, 8, 8, 8, 16, 8).expect("bgr masks");
        assert_eq!(bgr.encode(Rgb::from_hex(0x12_34_56)), 0x56_34_12);
    }

    #[test]
    fn pixel_format_rejects_bad_masks() {
        assert_eq!(
            PixelFormat::from_masks(0, 0, 8, 8, 16, 8),
            Err(GfxError::BadMasks)
        );
        assert_eq!(
            PixelFormat::from_masks(0, 8, 4, 8, 16, 8),
            Err(GfxError::BadMasks)
        );
        assert_eq!(
            PixelFormat::from_masks(30, 4, 8, 8, 16, 8),
            Err(GfxError::BadMasks)
        );
        assert_eq!(
            PixelFormat::from_masks(0, 8, 8, 8, 16, 8).map(|f| f.red_mask()),
            Ok(0xFF)
        );
    }

    #[test]
    fn canvas_clips_every_direction() {
        let (mut pixels, width, height) = canvas(4, 4);
        let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        fill_rect(&mut canvas, Rect::new(-2, -2, 3, 3), Rgb::WHITE);
        fill_rect(&mut canvas, Rect::new(3, 3, 10, 10), Rgb::WHITE);
        assert_eq!(canvas.get_pixel(0, 0), Rgb::WHITE);
        assert_eq!(canvas.get_pixel(2, 2), Rgb::BLACK);
        assert_eq!(canvas.get_pixel(3, 3), Rgb::WHITE);
        assert_eq!(canvas.get_pixel(99, 99), Rgb::BLACK);
    }

    #[test]
    fn vertical_gradient_hits_both_ends() {
        let (mut pixels, width, height) = canvas(1, 3);
        let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        fill_vertical_gradient(
            &mut canvas,
            Rect::new(0, 0, 1, 3),
            Rgb::from_hex(0x00_00_00),
            Rgb::from_hex(0xFF_FF_FF),
        );
        assert_eq!(canvas.get_pixel(0, 0), Rgb::BLACK);
        assert_eq!(canvas.get_pixel(0, 1), Rgb::from_hex(0x80_80_80));
        assert_eq!(canvas.get_pixel(0, 2), Rgb::WHITE);
    }

    #[test]
    fn alpha_blend_is_endpoint_exact() {
        let (mut pixels, width, height) = canvas(3, 1);
        let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        let mask = [0u8, 128, 255];
        let mask = AlphaMask::new(3, 1, &mask).expect("mask");
        blend_mask(&mut canvas, mask, 0, 0, Rgb::WHITE);
        assert_eq!(canvas.get_pixel(0, 0), Rgb::BLACK);
        assert_eq!(canvas.get_pixel(1, 0), Rgb::from_hex(0x80_80_80));
        assert_eq!(canvas.get_pixel(2, 0), Rgb::WHITE);
    }

    #[test]
    fn downscale_and_upscale_round_trip() {
        let source = [0u8, 100, 200, 255];
        let mask = AlphaMask::new(2, 2, &source).expect("mask");
        let mut half = [0u8; 1];
        let small = downscale_2x2(mask, &mut half).expect("downscale");
        assert_eq!(small.alpha(0, 0), 139);
        let mut doubled = [0u8; 4];
        let big = upscale_integer(small, 2, &mut doubled).expect("upscale");
        assert_eq!(big.width(), 2);
        assert_eq!(big.height(), 2);
        for y in 0..2 {
            for x in 0..2 {
                assert_eq!(big.alpha(x, y), 139);
            }
        }
    }

    #[test]
    fn progress_bar_clamps_and_draws_edges() {
        let (mut pixels, width, height) = canvas(20, 4);
        let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        draw_progress_bar(
            &mut canvas,
            Rect::new(0, 0, 20, 4),
            99,
            10,
            2,
            Rgb::from_hex(0x00_00_80),
            Rgb::WHITE,
        );
        assert_eq!(canvas.get_pixel(0, 0), Rgb::BLACK); // rounded corner
        assert_eq!(canvas.get_pixel(10, 2), Rgb::WHITE);
        assert_eq!(canvas.get_pixel(18, 2), Rgb::WHITE);
        assert_eq!(canvas.get_pixel(19, 2), Rgb::BLACK); // rounded right edge
    }

    #[test]
    fn zero_sized_operations_are_noops() {
        let (mut pixels, width, height) = canvas(2, 2);
        let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        fill_rect(&mut canvas, Rect::new(0, 0, 0, 0), Rgb::WHITE);
        fill_radial_gradient(&mut canvas, 0, 0, 0, Rgb::WHITE, Rgb::BLACK);
        let data = [1u8; 4];
        let mut output = [0u8; 4];
        assert!(matches!(
            downscale_2x2(
                AlphaMask::new(1, 1, &data[..1]).expect("tiny"),
                &mut output[..0]
            ),
            Err(GfxError::ZeroSize)
        ));
    }
}
