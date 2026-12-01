//! The boot-splash scene: deep-navy gradient, centred mark, progress line.
//!
//! The kernel and the host-side golden tests call the same [`render`] function,
//! so a screenshot comparison exercises the real drawing code rather than a
//! second implementation. Assets are passed in as an [`AlphaMask`]; this module
//! does not know where they came from.

use crate::{
    blend_mask_scaled, draw_progress_bar, fill_vertical_gradient, AlphaMask, GfxError, Rect, Rgb,
    Surface,
};

/// Background gradient at the top of the screen (`#0E3248`).
pub const BACKGROUND_TOP: Rgb = Rgb::from_hex(0x0E_32_48);
/// Background gradient at the bottom of the screen (`#05141E`).
pub const BACKGROUND_BOTTOM: Rgb = Rgb::from_hex(0x05_14_1E);
/// Mark gradient at the top (`#FFFFFF`).
pub const MARK_TOP: Rgb = Rgb::from_hex(0xFF_FF_FF);
/// Mark gradient at the bottom (`#C8D3DC`).
pub const MARK_BOTTOM: Rgb = Rgb::from_hex(0xC8_D3_DC);
/// Unfilled part of the progress line.
pub const PROGRESS_TRACK: Rgb = Rgb::from_hex(0x17_38_4C);
/// Filled part of the progress line.
pub const PROGRESS_FILL: Rgb = Rgb::from_hex(0xE6_ED_F3);

/// Where the mark and progress line were placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The mark's destination rectangle.
    pub mark: Rect,
    /// The progress line's destination rectangle.
    pub progress: Rect,
}

/// Compute the scene layout for a surface and mark size.
///
/// The mark is centred exactly. The progress line sits below it with a gap
/// proportional to the mark height, and is three quarters of the mark width
/// (clamped to the surface). A surface smaller than the mark returns
/// [`GfxError::TooLarge`], which the caller should treat as "skip the splash".
pub fn layout(
    surface_width: u32,
    surface_height: u32,
    mask_width: u32,
    mask_height: u32,
    scale: u32,
) -> Result<Layout, GfxError> {
    if surface_width == 0 || surface_height == 0 || mask_width == 0 || mask_height == 0 {
        return Err(GfxError::ZeroSize);
    }
    if scale == 0 {
        return Err(GfxError::BadScale);
    }
    let mark_width = mask_width.checked_mul(scale).ok_or(GfxError::TooLarge)?;
    let mark_height = mask_height.checked_mul(scale).ok_or(GfxError::TooLarge)?;
    if mark_width > surface_width || mark_height > surface_height {
        return Err(GfxError::TooLarge);
    }
    let mark_x = (surface_width - mark_width) / 2;
    let mark_y = (surface_height - mark_height) / 2;

    let gap = (mark_height / 12).max(12);
    let bar_height = (surface_height / 256).clamp(3, 8);
    let bar_width = (mark_width / 4 * 3).max(96).min(surface_width);
    let bar_x = (surface_width - bar_width) / 2;
    let mut bar_y = mark_y.saturating_add(mark_height).saturating_add(gap);
    if bar_y.saturating_add(bar_height) > surface_height {
        bar_y = surface_height.saturating_sub(bar_height);
    }

    let to_i32 = |value: u32| -> Result<i32, GfxError> {
        i32::try_from(value).map_err(|_| GfxError::TooLarge)
    };
    Ok(Layout {
        mark: Rect::new(to_i32(mark_x)?, to_i32(mark_y)?, mark_width, mark_height),
        progress: Rect::new(to_i32(bar_x)?, to_i32(bar_y)?, bar_width, bar_height),
    })
}

/// Draw the complete splash scene.
///
/// `progress` and `total` drive the rounded progress line. `fade` is the
/// mark's global opacity (`0` invisible, `255` fully opaque); the background
/// and the track are always drawn at full opacity so the screen never flashes
/// black during a fade.
pub fn render<S: Surface>(
    surface: &mut S,
    mask: AlphaMask<'_>,
    scale: u32,
    progress: u32,
    total: u32,
    fade: u8,
) -> Result<Layout, GfxError> {
    let layout = layout(
        surface.width(),
        surface.height(),
        mask.width(),
        mask.height(),
        scale,
    )?;
    fill_vertical_gradient(
        surface,
        Rect::new(0, 0, surface.width(), surface.height()),
        BACKGROUND_TOP,
        BACKGROUND_BOTTOM,
    );
    render_overlay(surface, mask, scale, progress, total, fade, layout)?;
    Ok(layout)
}

/// Repaint only the mark and progress-line regions.
///
/// This is the animation path: each fade step restores the background behind
/// the mark and line, then blends the mark at the new opacity. It touches a
/// small fraction of a 1080p screen instead of the whole surface.
pub fn render_overlay<S: Surface>(
    surface: &mut S,
    mask: AlphaMask<'_>,
    scale: u32,
    progress: u32,
    total: u32,
    fade: u8,
    layout: Layout,
) -> Result<(), GfxError> {
    let mark_width = mask.width().checked_mul(scale).ok_or(GfxError::TooLarge)?;
    let mark_height = mask.height().checked_mul(scale).ok_or(GfxError::TooLarge)?;
    fill_background_rect(
        surface,
        Rect::new(layout.mark.x, layout.mark.y, mark_width, mark_height),
    );
    blend_mask_scaled(
        surface,
        mask,
        layout.mark.x,
        layout.mark.y,
        scale,
        MARK_TOP,
        MARK_BOTTOM,
        fade,
    );
    render_progress(surface, layout, progress, total);
    Ok(())
}

/// Repaint the progress line without touching the mark.
///
/// This is the cheap path used by milestones after the mark has reached its
/// final opacity: only the bar's small rectangle is restored and redrawn.
pub fn render_progress<S: Surface>(surface: &mut S, layout: Layout, progress: u32, total: u32) {
    fill_background_rect(surface, layout.progress);
    draw_progress_bar(
        surface,
        layout.progress,
        progress,
        total,
        layout.progress.height / 2,
        PROGRESS_TRACK,
        PROGRESS_FILL,
    );
}

/// The background gradient colour at a screen row.
pub fn background_at(surface_height: u32, y: u32) -> Rgb {
    if surface_height <= 1 {
        return BACKGROUND_TOP;
    }
    BACKGROUND_TOP.lerp(
        BACKGROUND_BOTTOM,
        y.min(surface_height - 1),
        surface_height - 1,
    )
}

fn fill_background_rect<S: Surface>(surface: &mut S, rect: Rect) {
    let height = surface.height();
    let width = surface.width();
    if rect.width == 0 || rect.height == 0 {
        return;
    }
    let left = i64::from(rect.x);
    let top = i64::from(rect.y);
    let right = left + i64::from(rect.width);
    let bottom = top + i64::from(rect.height);
    let x0 = left.max(0).min(i64::from(width)) as u32;
    let y0 = top.max(0).min(i64::from(height)) as u32;
    let x1 = right.max(0).min(i64::from(width)) as u32;
    let y1 = bottom.max(0).min(i64::from(height)) as u32;
    for y in y0..y1 {
        let color = background_at(height, y);
        for x in x0..x1 {
            surface.put_pixel(x, y, color);
        }
    }
}

/// Clear a surface to the console background (black).
pub fn clear<S: Surface>(surface: &mut S) {
    crate::fill_rect(
        surface,
        Rect::new(0, 0, surface.width(), surface.height()),
        Rgb::BLACK,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Canvas;
    use std::vec;

    fn canvas(width: u32, height: u32) -> (std::vec::Vec<Rgb>, u32, u32) {
        (vec![Rgb::BLACK; (width * height) as usize], width, height)
    }

    #[test]
    fn mark_is_centred_for_even_and_odd_sizes() {
        let even = layout(1024, 768, 320, 320, 1).expect("layout");
        assert_eq!(even.mark.x, (1024 - 320) / 2);
        assert_eq!(even.mark.y, (768 - 320) / 2);
        assert_eq!(even.mark.x * 2 + even.mark.width as i32, 1024);

        let odd = layout(1025, 769, 192, 192, 1).expect("layout");
        assert_eq!(odd.mark.x, (1025 - 192) / 2);
        assert_eq!(odd.mark.y, (769 - 192) / 2);
    }

    #[test]
    fn mark_too_large_is_an_error() {
        assert_eq!(layout(320, 240, 320, 320, 1), Err(GfxError::TooLarge));
        assert_eq!(layout(800, 600, 320, 320, 0), Err(GfxError::BadScale));
    }

    #[test]
    fn fade_zero_leaves_the_background_and_fade_full_shows_the_mark() {
        let mask_data = [255u8; 4];
        let mask = AlphaMask::new(2, 2, &mask_data).expect("mask");
        let (mut pixels, width, height) = canvas(64, 64);
        let mut surface = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        render(&mut surface, mask, 1, 0, 5, 0).expect("render");
        let background = surface.get_pixel(32, 32);
        render(&mut surface, mask, 1, 0, 5, 255).expect("render");
        assert_ne!(surface.get_pixel(32, 32), background);
    }

    #[test]
    fn clear_returns_the_surface_to_black() {
        let (mut pixels, width, height) = canvas(8, 8);
        let mut surface = Canvas::new(width, height, width, &mut pixels).expect("canvas");
        fill_vertical_gradient(&mut surface, Rect::new(0, 0, 8, 8), Rgb::WHITE, Rgb::WHITE);
        clear(&mut surface);
        assert_eq!(surface.get_pixel(3, 3), Rgb::BLACK);
    }
}
