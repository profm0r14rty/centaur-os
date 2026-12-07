//! Kernel command-line options.
//!
//! Options are parsed once, early in `kmain_after_switch`, before ACPI/APIC/PCI
//! bring-up reads them. Unknown options are ignored with a warning so a typo
//! does not stop the boot.
//!
//! | Option | Effect |
//! | --- | --- |
//! | `console=serial` | logs and `debug_write` go to COM1 only |
//! | `console=fb` / `console=framebuffer` | framebuffer only |
//! | `console=both` / `all` | both sinks (default) |
//! | `quiet` | suppress `info` and `debug` records |
//! | `debug` | enable `debug` records (wins over `quiet`) |
//! | `root=NAME` | read by the file-system layer (`virtio`, `nvme`, `ahci`) |
//! | `snapshot=NAME` | CFS rollback target |
//! | `nomsi` | never program MSI/MSI-X; drivers use polling |
//! | `noapic` | do not program the I/O APIC (local APIC timer still runs) |
//! | `nox2apic` | use memory-mapped xAPIC even when x2APIC is available |
//! | `mitigations=off\|auto\|on` | parsed and reserved; no mitigations yet |
//! | `fb-log` | 2x glyphs and white-on-black for a readable phone photo |
//! | `splash=on\|off\|verbose` | boot splash policy (auto: on with a framebuffer, off in qtest) |
//! | `splash=hold` | test-image only: freeze the splash at the final step and full opacity |

use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use centaur_log::Level;

/// Console sink bit: serial.
const SINK_SERIAL: u8 = 1;
/// Console sink bit: framebuffer.
const SINK_FB: u8 = 2;

/// Selected console sinks.
static SINKS: AtomicU8 = AtomicU8::new(SINK_SERIAL | SINK_FB);
/// Whether `quiet` was requested.
static QUIET: AtomicBool = AtomicBool::new(false);
/// Whether `debug` was requested.
static DEBUG: AtomicBool = AtomicBool::new(false);
/// Whether MSI programming is disabled.
static NOMSI: AtomicBool = AtomicBool::new(false);
/// Whether I/O APIC programming is disabled.
static NOAPIC: AtomicBool = AtomicBool::new(false);
/// Whether x2APIC is disabled.
static NOX2APIC: AtomicBool = AtomicBool::new(false);
/// Whether the photo-readable framebuffer mode is enabled.
static FB_LOG: AtomicBool = AtomicBool::new(false);
/// Reserved mitigation policy: 0 auto, 1 off, 2 on.
static MITIGATIONS: AtomicU8 = AtomicU8::new(0);
/// Boot splash policy: 0 auto, 1 on, 2 off, 3 verbose (text console), 4 hold.
static SPLASH: AtomicU8 = AtomicU8::new(0);

/// How the boot splash should behave.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplashMode {
    /// Use a framebuffer splash unless this is a qtest build.
    Auto,
    /// Draw the splash even on a qtest build.
    On,
    /// Leave the text console visible from the first frame.
    Off,
    /// Same as [`SplashMode::Off`], but records that the user asked for
    /// verbose text rather than disabling the splash explicitly.
    Verbose,
    /// Test-image only: draw the splash at the final progress step and full
    /// opacity, then keep it there until handoff. This removes boot-time
    /// dependent fading from screenshot comparisons.
    #[cfg(feature = "splash-hold")]
    Hold,
}

/// Parse and apply the command line.
///
/// Must run after the framebuffer console is attached and before the APIC,
/// PCI, and file-system initialisation that consult the flags.
pub fn init(cmdline: &str) {
    let mut console = "both";
    let mut quiet = false;
    let mut debug = false;
    let mut photo = false;
    for token in cmdline.split_whitespace() {
        let (key, value) = match token.split_once('=') {
            Some((key, value)) => (key, Some(value)),
            None => (token, None),
        };
        match (key, value) {
            ("console", Some(value)) => console = value,
            ("console", None) => {
                crate::kqtest!("QTEST: option console-missing-value");
            }
            ("quiet", None) => quiet = true,
            ("debug", None) => debug = true,
            ("fb-log", None) => photo = true,
            ("nomsi", None) => {
                NOMSI.store(true, Ordering::Release);
                crate::kqtest!("QTEST: option nomsi");
            }
            ("noapic", None) => {
                NOAPIC.store(true, Ordering::Release);
                crate::kqtest!("QTEST: option noapic");
            }
            ("nox2apic", None) => {
                NOX2APIC.store(true, Ordering::Release);
                crate::kqtest!("QTEST: option nox2apic");
            }
            ("mitigations", Some(value)) => {
                let policy = match value {
                    "off" => 1,
                    "on" => 2,
                    "auto" => 0,
                    _ => {
                        crate::kqtest!("QTEST: option mitigations-unknown={value}");
                        0
                    }
                };
                MITIGATIONS.store(policy, Ordering::Release);
                crate::kqtest!("QTEST: option mitigations={value}");
            }
            ("splash", Some(value)) => {
                let policy = match value {
                    "on" => 1,
                    "off" => 2,
                    "verbose" => 3,
                    #[cfg(feature = "splash-hold")]
                    "hold" => 4,
                    _ => {
                        crate::kqtest!("QTEST: option splash-unknown={value}");
                        0
                    }
                };
                SPLASH.store(policy, Ordering::Release);
                crate::kqtest!("QTEST: option splash={value}");
            }
            ("splash", None) => {
                crate::kqtest!("QTEST: option splash-missing-value");
            }
            ("root" | "snapshot", _) => {}
            _ => {}
        }
    }

    let (serial, framebuffer) = match console {
        "serial" => (true, false),
        "fb" | "framebuffer" => (false, true),
        "both" | "all" | "default" => (true, true),
        other => {
            let _ = other;
            crate::kqtest!("QTEST: option console-unknown={other}");
            (true, true)
        }
    };
    let mut sinks = 0u8;
    if serial {
        sinks |= SINK_SERIAL;
    }
    if framebuffer {
        sinks |= SINK_FB;
    }
    SINKS.store(sinks, Ordering::Release);
    QUIET.store(quiet, Ordering::Release);
    DEBUG.store(debug, Ordering::Release);
    FB_LOG.store(photo, Ordering::Release);

    let level = if debug {
        Level::Debug
    } else if quiet {
        Level::Warn
    } else {
        Level::Info
    };
    centaur_log::set_max_level(level);

    crate::console::with(|console| {
        console.set_sinks(serial, framebuffer);
        if photo {
            console.set_fb_scale(2);
            console.set_photo(true);
        }
    });

    crate::kqtest!(
        "QTEST: option console={} quiet={} debug={} fb_log={}",
        if serial && framebuffer {
            "both"
        } else if serial {
            "serial"
        } else {
            "fb"
        },
        quiet,
        debug,
        photo
    );
    if quiet && !debug {
        crate::kqtest!("QTEST: loglevel warn");
    } else if debug {
        crate::kqtest!("QTEST: loglevel debug");
    }
}

/// Whether serial output is enabled.
pub fn serial_enabled() -> bool {
    SINKS.load(Ordering::Acquire) & SINK_SERIAL != 0
}

/// Whether the framebuffer receives output.
pub fn fb_enabled() -> bool {
    SINKS.load(Ordering::Acquire) & SINK_FB != 0
}

/// Whether MSI/MSI-X must not be programmed.
pub fn nomsi() -> bool {
    NOMSI.load(Ordering::Acquire)
}

/// Whether the I/O APIC must be left alone.
pub fn noapic() -> bool {
    NOAPIC.load(Ordering::Acquire)
}

/// Whether x2APIC is disabled even when CPUID advertises it.
pub fn nox2apic() -> bool {
    NOX2APIC.load(Ordering::Acquire)
}

/// Reserved mitigation policy name.
pub fn mitigations() -> &'static str {
    match MITIGATIONS.load(Ordering::Acquire) {
        1 => "off",
        2 => "on",
        _ => "auto",
    }
}

/// Whether the photo-readable framebuffer log is on.
pub fn fb_log() -> bool {
    FB_LOG.load(Ordering::Acquire)
}

/// The requested boot-splash policy.
pub fn splash_mode() -> SplashMode {
    match SPLASH.load(Ordering::Acquire) {
        1 => SplashMode::On,
        2 => SplashMode::Off,
        3 => SplashMode::Verbose,
        #[cfg(feature = "splash-hold")]
        4 => SplashMode::Hold,
        _ => SplashMode::Auto,
    }
}
