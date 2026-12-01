//! Property tests: arbitrary sizes, offsets, and masks must never panic.

use std::vec;
use std::vec::Vec;

use centaur_gfx::{
    blend_mask_scaled, draw_progress_bar, fill_radial_gradient, fill_rect, fill_vertical_gradient,
    AlphaMask, Canvas, PixelFormat, Rect, Rgb,
};
use proptest::prelude::*;

fn with_canvas<F>(width: u32, height: u32, mut draw: F)
where
    F: FnMut(&mut Canvas<'_>),
{
    let width = width.clamp(1, 96);
    let height = height.clamp(1, 96);
    let mut pixels = vec![Rgb::BLACK; (width * height) as usize];
    let mut canvas = Canvas::new(width, height, width, &mut pixels).expect("canvas");
    draw(&mut canvas);
}

proptest! {
    #[test]
    fn random_rectangles_never_panic(
        width in 0u32..4096,
        height in 0u32..4096,
        x in -4096i32..4096,
        y in -4096i32..4096,
        rect_width in 0u32..8192,
        rect_height in 0u32..8192,
        top in any::<u32>(),
        bottom in any::<u32>(),
    ) {
        with_canvas(width, height, |canvas| {
            let rect = Rect::new(x, y, rect_width, rect_height);
            fill_rect(canvas, rect, Rgb::from_hex(top));
            fill_vertical_gradient(canvas, rect, Rgb::from_hex(top), Rgb::from_hex(bottom));
            fill_radial_gradient(canvas, x, y, rect_width, Rgb::from_hex(top), Rgb::from_hex(bottom));
            draw_progress_bar(
                canvas,
                rect,
                rect_width,
                rect_height.max(1),
                rect_height / 2,
                Rgb::from_hex(top),
                Rgb::from_hex(bottom),
            );
        });
    }

    #[test]
    fn random_masks_and_offsets_never_panic(
        width in 0u32..64,
        height in 0u32..64,
        data_len in 0usize..4096,
        x in -128i32..128,
        y in -128i32..128,
        scale in 0u32..4,
        opacity in any::<u8>(),
        color in any::<u32>(),
    ) {
        let data: Vec<u8> = (0..data_len).map(|index| (index * 37) as u8).collect();
        let mask = match AlphaMask::new(width, height, &data) {
            Ok(mask) => mask,
            Err(_) => return Ok(()),
        };
        with_canvas(width, height, |canvas| {
            blend_mask_scaled(
                canvas,
                mask,
                x,
                y,
                scale,
                Rgb::from_hex(color),
                Rgb::from_hex(!color),
                opacity,
            );
        });
    }

    #[test]
    fn random_pixel_masks_never_panic(
        shifts in prop::array::uniform6(0u8..40),
        sizes in prop::array::uniform6(0u8..12),
    ) {
        let format = PixelFormat::from_masks(
            shifts[0], sizes[0], shifts[1], sizes[1], shifts[2], sizes[2],
        );
        if let Ok(format) = format {
            for color in [0u32, 0xFF, 0x12_34_56, u32::MAX] {
                let encoded = format.encode(Rgb::from_hex(color));
                prop_assert_eq!(encoded & !(format.red_mask() | format.green_mask() | format.blue_mask()) as u32, 0);
            }
        }
    }
}
