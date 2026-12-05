//! Boot splash: draw the brand mark, animate a progress line, hand off cleanly.
//!
//! The splash is deliberately self-contained. It owns no heap allocation, takes
//! no scheduler lock, and needs no interrupts: every animation step reads the
//! TSC and repaints only the mark and progress-line rectangles. The text
//! console keeps its normal state but its framebuffer sink is suppressed while
//! the splash is active, so logs still reach serial and [`crate::logring`].
//!
//! # Failure and test modes
//!
//! A missing or unsupported framebuffer, `splash=off`, `splash=verbose`, and a
//! qtest build all leave the text console untouched. A panic calls [`abort`],
//! which drops the suppression before the red panic banner is printed.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use centaur_gfx::{scene, AlphaMask, PixelFormat, Rgb, Surface};
use centaur_lock::IrqSpinLock;
use centaur_trace::events;

use crate::{bootopts::SplashMode, cpu, hoofprint, timer};

/// The 320-pixel alpha mark (raw 8-bit samples, row-major).
const LOGO_320: &[u8] = include_bytes!("../../assets/brand/boot-logo-320.alpha");
/// The 192-pixel alpha mark.
const LOGO_192: &[u8] = include_bytes!("../../assets/brand/boot-logo-192.alpha");

const _: () = assert!(LOGO_320.len() == 320 * 320);
const _: () = assert!(LOGO_192.len() == 192 * 192);

/// Total number of progress milestones: memory, interrupts, drivers, fs mount,
/// userland start.
pub const MILESTONES: u32 = 5;
/// Fade-in duration in nanoseconds.
const FADE_IN_NS: u64 = 250_000_000;
/// Fade-out duration in nanoseconds.
const FADE_OUT_NS: u64 = 150_000_000;
/// Colour painted behind a panic that interrupted the splash.
const PANIC_BACKGROUND: Rgb = Rgb::from_hex(0x2A_00_00);

/// The framebuffer surface used by the splash.
struct FramebufferSurface {
    base: usize,
    width: u32,
    height: u32,
    pitch_pixels: u32,
    format: PixelFormat,
}

impl Surface for FramebufferSurface {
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
        let offset = (y as usize) * (self.pitch_pixels as usize) + x as usize;
        let address = (self.base + offset * 4) as *const u32;
        // SAFETY: the bounds check above keeps `address` inside the linear
        // framebuffer that Limine described and the page tables map. The
        // framebuffer is memory-mapped I/O, so the read is volatile.
        let pixel = unsafe { core::ptr::read_volatile(address) };
        self.format.decode(pixel)
    }

    fn put_pixel(&mut self, x: u32, y: u32, color: Rgb) {
        if x >= self.width || y >= self.height {
            return;
        }
        let offset = (y as usize) * (self.pitch_pixels as usize) + x as usize;
        let address = (self.base + offset * 4) as *mut u32;
        // SAFETY: the bounds check above keeps `address` inside the validated
        // framebuffer mapping. The store is volatile because the range is MMIO.
        unsafe {
            core::ptr::write_volatile(address, self.format.encode(color));
        }
    }
}

struct Splash {
    surface: FramebufferSurface,
    mask: AlphaMask<'static>,
    scale: u32,
    layout: scene::Layout,
    progress: u32,
    total: u32,
    start_tsc: u64,
    draw_cycles: u64,
    last_fade: u8,
    finished: bool,
}

static SPLASH: IrqSpinLock<Option<Splash>> = IrqSpinLock::new(None);
/// Set while another renderer owns the framebuffer.
static SUPPRESSED: AtomicBool = AtomicBool::new(false);
/// Fast check for the handoff and panic paths.
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Total TSC cycles spent in splash drawing, for the boot report.
static DRAW_CYCLES: AtomicU64 = AtomicU64::new(0);

/// Whether the framebuffer console must skip drawing.
#[inline(always)]
pub fn fb_suppressed() -> bool {
    SUPPRESSED.load(Ordering::Relaxed)
}

/// Whether the splash currently owns the framebuffer.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Try to start the splash on Limine's framebuffer.
///
/// Returns `true` when the first frame was drawn. Any validation failure is
/// silent here; the caller's framebuffer warning is the authoritative message.
pub fn init() -> bool {
    let enable = match crate::bootopts::splash_mode() {
        SplashMode::On => true,
        SplashMode::Off | SplashMode::Verbose => false,
        SplashMode::Auto => !cfg!(feature = "checkpoints"),
    };
    if !enable {
        return false;
    }
    let Some(response) = crate::FRAMEBUFFER.response() else {
        return false;
    };
    let Some(framebuffer) = response.framebuffers().first() else {
        return false;
    };
    if framebuffer.bpp != 32 {
        return false;
    }
    let Ok(width) = u32::try_from(framebuffer.width) else {
        return false;
    };
    let Ok(height) = u32::try_from(framebuffer.height) else {
        return false;
    };
    let Ok(pitch) = u32::try_from(framebuffer.pitch) else {
        return false;
    };
    if width < 640 || height < 480 || pitch % 4 != 0 || pitch < width.saturating_mul(4) {
        return false;
    }
    let Some(row_pixels) = pitch.checked_div(4) else {
        return false;
    };
    let Ok(format) = PixelFormat::from_masks(
        framebuffer.red_mask_shift,
        framebuffer.red_mask_size,
        framebuffer.green_mask_shift,
        framebuffer.green_mask_size,
        framebuffer.blue_mask_shift,
        framebuffer.blue_mask_size,
    ) else {
        return false;
    };
    let base = framebuffer.address() as usize;
    if base == 0 || base % 4 != 0 {
        return false;
    }

    let minimum = width.min(height);
    let (data, mask_size, scale) = if minimum >= 2160 {
        // 4K and above: double the 320 mark rather than embed another asset.
        (LOGO_320, 320u32, 2u32)
    } else if minimum >= 720 {
        (LOGO_320, 320u32, 1u32)
    } else if minimum >= 480 {
        (LOGO_192, 192u32, 1u32)
    } else {
        return false;
    };
    let Ok(mask) = AlphaMask::new(mask_size, mask_size, data) else {
        return false;
    };
    let Ok(layout) = scene::layout(width, height, mask_size, mask_size, scale) else {
        return false;
    };
    let mut surface = FramebufferSurface {
        base,
        width,
        height,
        pitch_pixels: row_pixels,
        format,
    };
    let start = cpu::rdtsc();
    let draw_start = cpu::rdtsc();
    if scene::render(&mut surface, mask, scale, 0, MILESTONES, 0).is_err() {
        return false;
    }
    let draw_cycles = cpu::rdtsc().wrapping_sub(draw_start);
    let splash = Splash {
        surface,
        mask,
        scale,
        layout,
        progress: 0,
        total: MILESTONES,
        start_tsc: start,
        draw_cycles,
        last_fade: 0,
        finished: false,
    };
    *SPLASH.lock() = Some(splash);
    ACTIVE.store(true, Ordering::Release);
    SUPPRESSED.store(true, Ordering::Release);
    DRAW_CYCLES.store(draw_cycles, Ordering::Relaxed);
    hoofprint::record_now(events::SPLASH_START, [start as u32, width, height]);
    crate::kqtest!(
        "QTEST: splash first-frame width={} height={} mark={} scale={}",
        width,
        height,
        mask_size,
        scale
    );
    true
}

/// Point the splash at the write-combining framebuffer after the CR3 switch.
///
/// Pixels already drawn through the HHDM alias remain visible because both
/// mappings refer to the same physical range. Later animation steps use `base`.
pub fn rebase(base: usize) {
    if !active() || base == 0 {
        return;
    }
    let mut guard = SPLASH.lock();
    if let Some(splash) = guard.as_mut() {
        splash.surface.base = base;
        // Rebuilding the text console clears the screen on the new mapping.
        // Repaint the first frame so the splash is not lost at the switch.
        let fade = fade_alpha(splash.start_tsc, cpu::rdtsc());
        let draw_start = cpu::rdtsc();
        if scene::render(
            &mut splash.surface,
            splash.mask,
            splash.scale,
            splash.progress,
            splash.total,
            fade,
        )
        .is_ok()
        {
            let cycles = cpu::rdtsc().wrapping_sub(draw_start);
            splash.draw_cycles = splash.draw_cycles.saturating_add(cycles);
            splash.last_fade = fade;
            DRAW_CYCLES.store(splash.draw_cycles, Ordering::Relaxed);
        }
    }
}

/// Advance the progress line and the fade-in at a boot milestone.
///
/// `done` is the number of completed milestones; `total` is the milestone
/// count. Values are clamped, so a caller cannot make the bar overflow.
pub fn step(done: u32, total: u32) {
    if !active() {
        return;
    }
    let done = done.min(total);
    let mut report = None;
    let mut guard = SPLASH.lock();
    let Some(splash) = guard.as_mut() else {
        return;
    };
    splash.progress = done;
    splash.total = total.max(1);
    let now = cpu::rdtsc();
    let fade = fade_alpha(splash.start_tsc, now);
    let draw_start = cpu::rdtsc();
    // The background is already clean from the previous frame. Blending a
    // higher opacity over the previous mark is visually a fade-in and avoids
    // restoring the whole mark rectangle at every milestone.
    if fade != splash.last_fade {
        centaur_gfx::blend_mask_scaled(
            &mut splash.surface,
            splash.mask,
            splash.layout.mark.x,
            splash.layout.mark.y,
            splash.scale,
            scene::MARK_TOP,
            scene::MARK_BOTTOM,
            fade,
        );
        splash.last_fade = fade;
    }
    scene::render_progress(
        &mut splash.surface,
        splash.layout,
        splash.progress,
        splash.total,
    );
    let cycles = cpu::rdtsc().wrapping_sub(draw_start);
    splash.draw_cycles = splash.draw_cycles.saturating_add(cycles);
    DRAW_CYCLES.store(splash.draw_cycles, Ordering::Relaxed);
    if done >= splash.total && !splash.finished {
        splash.finished = true;
        report = Some((splash.draw_cycles, splash.total));
    }
    drop(guard);
    if let Some((cycles, total)) = report {
        hoofprint::record_now(events::SPLASH_END, [now as u32, cycles as u32, total]);
        let hz = timer::tsc_hz();
        let nanos = cycles
            .saturating_mul(1_000_000_000)
            .checked_div(hz)
            .unwrap_or(0);
        let _ = nanos;
        crate::kqtest!("QTEST: splash cost_cycles={} cost_ns={}", cycles, nanos);
    }
}

/// Fade out, clear the screen, and give the framebuffer back to the console.
///
/// Called from `INFO_SPLASH_DONE` when PID 1 reaches the shell or login. A
/// second call is a no-op. The busy-wait is bounded (about 150 ms) and needs no
/// timer interrupt.
pub fn handoff() {
    if !ACTIVE
        .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        return;
    }
    let mut guard = SPLASH.lock();
    if let Some(splash) = guard.as_mut() {
        let hz = timer::tsc_hz();
        if hz != 0 {
            let cycles = hz.saturating_mul(FADE_OUT_NS) / 1_000_000_000;
            let start = cpu::rdtsc();
            let frames = 8u32;
            for frame in 0..=frames {
                let elapsed = cpu::rdtsc().wrapping_sub(start);
                let fraction = elapsed
                    .saturating_mul(255)
                    .checked_div(cycles)
                    .unwrap_or(255)
                    .min(255) as u8;
                let fade = 255u8.saturating_sub(fraction);
                let _ = scene::render_overlay(
                    &mut splash.surface,
                    splash.mask,
                    splash.scale,
                    splash.progress,
                    splash.total,
                    fade,
                    splash.layout,
                );
                if frame != frames {
                    let target =
                        start + cycles.saturating_mul(u64::from(frame + 1)) / u64::from(frames);
                    while cpu::rdtsc() < target {
                        core::hint::spin_loop();
                    }
                }
            }
        }
        scene::clear(&mut splash.surface);
    }
    drop(guard);
    SUPPRESSED.store(false, Ordering::Release);
    crate::console::with(|console| console.resume_from_splash(true));
    crate::kqtest!("QTEST: splash handoff");
}

/// Stop the splash immediately and clear the framebuffer for the panic text.
///
/// Panics may interrupt a draw, so this uses a non-blocking lock. Even when the
/// lock is busy the suppression flag is cleared, which is the important part:
/// the panic banner must never be hidden behind a splash.
pub fn abort() {
    if !ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    SUPPRESSED.store(false, Ordering::Release);
    if let Some(mut guard) = SPLASH.try_lock() {
        if let Some(splash) = guard.as_mut() {
            fill_panic_backdrop(&mut splash.surface);
        }
    }
    crate::console::try_with(|console| console.resume_from_splash(false));
}

fn fill_panic_backdrop(surface: &mut FramebufferSurface) {
    centaur_gfx::fill_rect(
        surface,
        centaur_gfx::Rect::new(0, 0, surface.width(), surface.height()),
        PANIC_BACKGROUND,
    );
}

fn fade_alpha(start: u64, now: u64) -> u8 {
    let hz = fade_hz();
    let elapsed = now.wrapping_sub(start);
    let duration = hz.saturating_mul(FADE_IN_NS) / 1_000_000_000;
    elapsed
        .min(duration)
        .saturating_mul(255)
        .checked_div(duration)
        .unwrap_or(255) as u8
}

/// TSC frequency for the fade before [`timer::tsc_hz`] is calibrated.
///
/// CPUID leaf 0x15 publishes the crystal clock and the TSC/crystal ratio; leaf
/// 0x16 publishes the nominal base frequency. Many virtual CPUs expose neither,
/// so fall back to 3 GHz. The fade only needs to be "about 250 ms", and a wrong
/// guess costs a slightly faster or slower animation, not correctness.
fn fade_hz() -> u64 {
    let calibrated = timer::tsc_hz();
    if calibrated != 0 {
        return calibrated;
    }
    let ratio = cpu::cpuid(0x15, 0);
    if ratio.ecx != 0 && ratio.ebx != 0 && ratio.eax != 0 {
        let hz = (u64::from(ratio.ecx) * u64::from(ratio.ebx)) / u64::from(ratio.eax);
        if hz != 0 {
            return hz;
        }
    }
    let base = cpu::cpuid(0x16, 0);
    if base.eax != 0 {
        return u64::from(base.eax) * 1_000_000;
    }
    3_000_000_000
}

/// Busy-wait for `milliseconds` using the TSC.
///
/// Used only by qtest screenshot cases, which need the scene to stay still long
/// enough for the host monitor to capture it. The normal boot never calls this.
#[cfg(any(feature = "qtest-splash", feature = "qtest-splash-panic"))]
pub fn hold_ms(milliseconds: u64) {
    let hz = timer::tsc_hz();
    if hz == 0 {
        return;
    }
    let cycles = hz.saturating_mul(milliseconds) / 1_000;
    let start = cpu::rdtsc();
    while cpu::rdtsc().wrapping_sub(start) < cycles {
        core::hint::spin_loop();
    }
}
