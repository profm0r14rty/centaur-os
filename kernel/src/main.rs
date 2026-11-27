//! Chiron kernel entry point and early boot.
//!
//! [`_start`] records the stack bounds and hands off to [`kmain`], which
//! initialises COM1, validates and attaches Limine's framebuffer, installs the
//! console and logger, prints the boot banner and memory map, and finally emits
//! the `QTEST: boot ok` marker before halting.
//!
//! With the `qtest-panic` feature the kernel deliberately panics after the boot
//! information instead, which lets `cargo xtask qtest` exercise the panic path.

#![no_std]
#![no_main]

mod acpi;
mod apic;
mod console;
mod cpu;
mod fb;
mod features;
mod gdt;
mod idt;
mod log;
mod mmio;
mod panic;
mod rand;
mod serial;
mod sync;
mod time;
mod timer;
mod trap;

use core::fmt::Write;

use centaur_log::{debug, info, warn};
use limine::request::{
    ExecutableAddressRequest, FramebufferRequest, HhdmRequest, MemmapRequest, ModulesRequest,
    RsdpRequest,
};
use limine::{BaseRevision, RequestsEndMarker, RequestsStartMarker};

use crate::console::Console;
use crate::fb::FbConsole;
use crate::serial::SerialPort;

/// Limine requests start marker; the bootloader ignores requests before it.
#[used]
#[link_section = ".requests_start"]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

/// Request a specific Limine base revision (currently the highest supported).
#[used]
#[link_section = ".requests"]
static BASE_REVISION: BaseRevision = BaseRevision::new();

/// Request a framebuffer.
#[used]
#[link_section = ".requests"]
static FRAMEBUFFER: FramebufferRequest = FramebufferRequest::new();

/// Request the memory map.
#[used]
#[link_section = ".requests"]
static MEMORY_MAP: MemmapRequest = MemmapRequest::new();

/// Request the higher-half direct map offset.
#[used]
#[link_section = ".requests"]
static HHDM: HhdmRequest = HhdmRequest::new();

/// Request the RSDP (ACPI root) address.
#[used]
#[link_section = ".requests"]
static RSDP: RsdpRequest = RsdpRequest::new();

/// Request the executable's physical and virtual base addresses.
#[used]
#[link_section = ".requests"]
static EXECUTABLE_ADDRESS: ExecutableAddressRequest = ExecutableAddressRequest::new();

/// Request the list of loaded boot modules.
#[used]
#[link_section = ".requests"]
static MODULES: ModulesRequest = ModulesRequest::new();

/// Limine requests end marker; the bootloader ignores requests after it.
#[used]
#[link_section = ".requests_end"]
static REQUESTS_END: RequestsEndMarker = RequestsEndMarker::new();

/// The kernel entry point, called by Limine.
///
/// Limine drops us here in 64-bit long mode with paging and a stack already
/// set up; there is no C runtime, so we cannot unwind or return.
#[no_mangle]
pub extern "C" fn _start() -> ! {
    cpu::init_stack_bounds();
    kmain();
}

/// Main kernel routine: bring up the console and logger, report boot
/// information, then either run the normal smoke-test exit or panic on purpose.
fn kmain() -> ! {
    let mut serial = SerialPort::com1();
    serial.init();
    let _ = writeln!(serial, "CentaurOS / Chiron kernel booting (early serial)");

    if !BASE_REVISION.is_supported() {
        let _ = writeln!(serial, "warning: unsupported Limine base revision");
    }

    let framebuffer = attach_framebuffer(&mut serial);
    let mut boot_console = Console::new(serial);
    boot_console.set_fb(framebuffer);
    console::init(boot_console);
    log::init();

    info!(target: "boot", "CentaurOS / Chiron kernel booting");
    if !BASE_REVISION.is_supported() {
        warn!(target: "boot", "unsupported Limine base revision");
    }

    if let Some((width, height, cols, rows)) = console::with(|c| c.fb_geometry()).flatten() {
        info!(
            target: "fb",
            "framebuffer {}x{} text {}x{}",
            width,
            height,
            cols,
            rows
        );
    }

    let hhdm = HHDM.response().map_or(0, |resp| resp.offset);
    if hhdm != 0 {
        info!(target: "mm", "HHDM offset: {:#x}", hhdm);
    }

    if let Some(resp) = MEMORY_MAP.response() {
        for entry in resp.entries() {
            info!(
                target: "mm",
                "memmap: {:#x}-{:#x} type={} ({})",
                entry.base,
                entry.base + entry.length,
                entry.type_,
                memmap_type(entry.type_),
            );
        }
    }

    // A debug record is filtered out at the default Info level; it documents
    // that the runtime filter is in effect without adding noise to the boot
    // log.
    debug!(target: "boot", "logger filter is Info by default");

    // Exercise the RX path without blocking: if a byte was typed into the
    // serial console during boot, report it. qtest sends no input, so this is
    // normally silent.
    if let Some(byte) = console::with(|c| c.serial_mut().try_read_byte()).flatten() {
        info!(target: "serial", "RX: {:#04x}", byte);
    }

    // CPU features, descriptor tables, and the interrupt entry path come up
    // before any device work. Interrupts stay disabled until the timer is ready.
    let cpu_features = features::init();
    gdt::init();
    idt::init();
    info!(target: "cpu", "GDT, TSS, and IDT loaded (256 gates)");

    // Limine's HHDM covers RAM, not the MMIO holes below 4 GiB. Install the
    // small fixed window used by the APIC, I/O APIC, and HPET.
    let (exec_physical, exec_virtual) = EXECUTABLE_ADDRESS.response().map_or((0, 0), |response| {
        (response.physical_base, response.virtual_base)
    });
    if !mmio::init(hhdm, exec_physical, exec_virtual) {
        warn!(target: "mmio", "MMIO window unavailable; APIC and HPET cannot be used");
    }

    // ACPI static tables describe the APIC topology and the HPET. There is no
    // AML interpreter; see the module documentation for that limitation.
    let acpi = match RSDP.response() {
        Some(response) => acpi::init(response.address as u64, hhdm),
        None => {
            warn!(target: "acpi", "bootloader did not provide an RSDP");
            None
        }
    };

    let mut timer_ready = false;
    if let Some(acpi) = &acpi {
        if apic::init(acpi) {
            timer_ready = timer::init(acpi);
        } else {
            warn!(target: "apic", "APIC bring-up failed; timer stays off");
        }
    } else {
        warn!(target: "boot", "no ACPI tables; APIC and timer are unavailable");
    }

    rand::init(&cpu_features);
    if rand::self_test() {
        crate::kprintln!("QTEST: rng ok");
    } else {
        warn!(target: "rng", "CSPRNG self-test failed");
    }

    if !trap::self_test() {
        panic!("trap self-test failed");
    }

    if timer_ready {
        cpu::enable_interrupts();
        let result = timer::self_test();
        info!(
            target: "time",
            "self-test: ticks={} delta={} start={} end={} monotonic={}",
            timer::ticks(),
            result.tick_delta,
            result.start_ns,
            result.end_ns,
            result.monotonic,
        );
        if result.passed() {
            crate::kprintln!("QTEST: ticks ok delta={}", result.tick_delta);
            crate::kprintln!(
                "QTEST: monotonic ok start={} end={}",
                result.start_ns,
                result.end_ns
            );
        } else {
            warn!(target: "time", "timer self-test failed: {:?}", result);
        }
    }

    #[cfg(feature = "qtest-double-fault")]
    {
        info!(target: "qtest", "double-fault: corrupting the stack pointer");
        crate::kprintln!("QTEST: double-fault triggering");
        trap::raise_double_fault();
    }

    #[cfg(feature = "qtest-panic")]
    {
        info!(target: "qtest", "panic-expected: triggering");
        crate::kprintln!("QTEST: panic-expected");
        panic!("qtest panic-expected");
    }

    #[cfg(not(any(feature = "qtest-panic", feature = "qtest-double-fault")))]
    {
        // QTEST marker, then exit QEMU via isa-debug-exit with value 0x10,
        // which QEMU turns into exit code (0x10 << 1) | 1 == 33. Without the
        // device attached this write is ignored and the kernel idles.
        crate::kprintln!("QTEST: boot ok");
        cpu::isa_debug_exit(cpu::QTEST_BOOT_OK);
        cpu::halt_loop();
    }
}

/// Validate and construct the framebuffer console.
///
/// Any failure is reported on serial and leaves the kernel with serial-only
/// output; a broken framebuffer must never prevent boot.
fn attach_framebuffer(serial: &mut SerialPort) -> Option<FbConsole> {
    let response = FRAMEBUFFER.response()?;
    let framebuffer = response.framebuffers().first()?;
    match FbConsole::from_limine(framebuffer) {
        Ok(console) => Some(console),
        Err(error) => {
            let _ = writeln!(
                serial,
                "warning: framebuffer disabled: {} (bpp={}, pitch={})",
                error.message(),
                framebuffer.bpp,
                framebuffer.pitch,
            );
            None
        }
    }
}

/// Human-readable name for a Limine memory-map entry type.
fn memmap_type(type_: u64) -> &'static str {
    use limine::memmap::{
        MEMMAP_ACPI_NVS, MEMMAP_ACPI_RECLAIMABLE, MEMMAP_BAD_MEMORY, MEMMAP_BOOTLOADER_RECLAIMABLE,
        MEMMAP_EXECUTABLE_AND_MODULES, MEMMAP_FRAMEBUFFER, MEMMAP_MAPPED_RESERVED, MEMMAP_RESERVED,
        MEMMAP_USABLE,
    };
    match type_ {
        MEMMAP_USABLE => "usable",
        MEMMAP_RESERVED => "reserved",
        MEMMAP_ACPI_RECLAIMABLE => "acpi-reclaimable",
        MEMMAP_ACPI_NVS => "acpi-nvs",
        MEMMAP_BAD_MEMORY => "bad-memory",
        MEMMAP_BOOTLOADER_RECLAIMABLE => "bootloader-reclaimable",
        MEMMAP_EXECUTABLE_AND_MODULES => "kernel-and-modules",
        MEMMAP_FRAMEBUFFER => "framebuffer",
        MEMMAP_MAPPED_RESERVED => "mapped-reserved",
        _ => "unknown",
    }
}
