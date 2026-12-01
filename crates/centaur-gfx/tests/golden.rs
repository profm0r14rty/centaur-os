//! Golden-image comparisons for the real brand mark.
//!
//! Run `CENTAUR_GFX_BLESS=1 cargo test -p centaur-gfx --test golden` to rewrite
//! the PPM fixtures after an intentional renderer change. The fixtures are
//! ordinary binary PPM files and are committed with the crate.

use std::fs;
use std::path::PathBuf;
use std::vec;
use std::vec::Vec;

use centaur_gfx::scene;
use centaur_gfx::{blend_mask, fill_vertical_gradient, AlphaMask, Canvas, Rect, Rgb};

const LOGO_320: &[u8] = include_bytes!("../../../assets/brand/boot-logo-320.alpha");
const LOGO_192: &[u8] = include_bytes!("../../../assets/brand/boot-logo-192.alpha");

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn encode_ppm(width: u32, height: u32, pixels: &[Rgb]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + pixels.len() * 3);
    out.extend_from_slice(format!("P6\n{width} {height}\n255\n").as_bytes());
    for pixel in pixels {
        out.push(pixel.r);
        out.push(pixel.g);
        out.push(pixel.b);
    }
    out
}

fn decode_ppm(bytes: &[u8]) -> (u32, u32, Vec<Rgb>) {
    let mut index = 0usize;
    let mut token = || -> Vec<u8> {
        loop {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if bytes.get(index) == Some(&b'#') {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
                continue;
            }
            break;
        }
        let start = index;
        while index < bytes.len() && !bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        bytes[start..index].to_vec()
    };
    assert_eq!(token(), b"P6");
    let width: u32 = String::from_utf8(token())
        .expect("width")
        .parse()
        .expect("width");
    let height: u32 = String::from_utf8(token())
        .expect("height")
        .parse()
        .expect("height");
    let maxval: u32 = String::from_utf8(token())
        .expect("maxval")
        .parse()
        .expect("maxval");
    assert_eq!(maxval, 255);
    // Exactly one whitespace byte follows the maxval token.
    assert!(index < bytes.len());
    index += 1;
    let body = &bytes[index..];
    assert_eq!(body.len(), width as usize * height as usize * 3);
    let pixels = body
        .as_chunks::<3>()
        .0
        .iter()
        .map(|pixel| Rgb::new(pixel[0], pixel[1], pixel[2]))
        .collect();
    (width, height, pixels)
}

fn compare_or_bless(name: &str, width: u32, height: u32, pixels: &[Rgb]) {
    let path = fixture_path(name);
    let encoded = encode_ppm(width, height, pixels);
    if std::env::var_os("CENTAUR_GFX_BLESS").is_some() {
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixtures dir");
        fs::write(&path, &encoded).expect("write fixture");
        return;
    }
    let stored = fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "missing fixture {}: {error}; run CENTAUR_GFX_BLESS=1 cargo test -p centaur-gfx --test golden",
            path.display()
        )
    });
    let (stored_width, stored_height, stored_pixels) = decode_ppm(&stored);
    assert_eq!(
        (stored_width, stored_height),
        (width, height),
        "{name}: size"
    );
    assert_eq!(stored_pixels.len(), pixels.len(), "{name}: pixel count");
    for (index, (stored, actual)) in stored_pixels.iter().zip(pixels).enumerate() {
        assert_eq!(stored, actual, "{name}: pixel {index} differs");
    }
}

fn render_mark(size: u32, data: &[u8]) -> (u32, u32, Vec<Rgb>) {
    let mut pixels = vec![Rgb::BLACK; (size * size) as usize];
    let mut canvas = Canvas::new(size, size, size, &mut pixels).expect("canvas");
    fill_vertical_gradient(
        &mut canvas,
        Rect::new(0, 0, size, size),
        scene::BACKGROUND_TOP,
        scene::BACKGROUND_BOTTOM,
    );
    let mask = AlphaMask::new(size, size, data).expect("mask");
    blend_mask(&mut canvas, mask, 0, 0, scene::MARK_TOP);
    (size, size, pixels)
}

#[test]
fn logo_320_matches_golden() {
    let (width, height, pixels) = render_mark(320, LOGO_320);
    compare_or_bless("logo-320.ppm", width, height, &pixels);
}

#[test]
fn logo_192_matches_golden() {
    let (width, height, pixels) = render_mark(192, LOGO_192);
    compare_or_bless("logo-192.ppm", width, height, &pixels);
}

#[test]
fn splash_1024x768_matches_golden() {
    let mut pixels = vec![Rgb::BLACK; 1024 * 768];
    let mut canvas = Canvas::new(1024, 768, 1024, &mut pixels).expect("canvas");
    let mask = AlphaMask::new(320, 320, LOGO_320).expect("mask");
    scene::render(&mut canvas, mask, 1, 5, 5, 255).expect("render splash");
    compare_or_bless("splash-1024x768.ppm", 1024, 768, &pixels);
}
