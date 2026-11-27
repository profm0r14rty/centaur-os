//! Chiron kernel entry point and early boot.
//!
//! [`_start`] hands off to [`kmain`], which initialises COM1, prints a banner,
//! dumps the memory map and HHDM offset reported by Limine, emits the
//! `QTEST: boot ok` marker, then halts.

#![no_std]
#![no_main]

mod serial;

use core::fmt::Write;
use core::panic::PanicInfo;

use limine::request::{
    ExecutableAddressRequest, FramebufferRequest, HhdmRequest, MemmapRequest, ModulesRequest,
    RsdpRequest,
};
use limine::{BaseRevision, RequestsEndMarker, RequestsStartMarker};

/// Limine requests start marker; the bootloader ignores requests before it.
#[used]
#[link_section = ".requests_start"]
static REQUESTS_START: RequestsStartMarker = RequestsStartMarker::new();

/// Request a specific Limine base revision (currently the highest supported).
#[used]
#[link_section = ".requests"]
static BASE_REVISION: BaseRevision = BaseRevision::new();

/// Request a framebuffer (not drawn to yet, but part of the boot contract).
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
    kmain();
}

/// Main kernel routine: initialise serial, report boot information, then halt.
fn kmain() -> ! {
    let mut serial = serial::SerialPort::com1();
    serial.init();

    let _ = writeln!(serial, "CentaurOS / Chiron kernel booting");

    if !BASE_REVISION.is_supported() {
        let _ = writeln!(serial, "warning: unsupported Limine base revision");
    }

    if let Some(resp) = HHDM.response() {
        let _ = writeln!(serial, "HHDM offset: {:#x}", resp.offset);
    }

    if let Some(resp) = MEMORY_MAP.response() {
        for entry in resp.entries() {
            let _ = writeln!(
                serial,
                "memmap: {:#x}-{:#x} type={} ({})",
                entry.base,
                entry.base + entry.length,
                entry.type_,
                memmap_type(entry.type_),
            );
        }
    }

    // QTEST marker, then exit QEMU via isa-debug-exit with value 0x10, which
    // QEMU turns into exit code (0x10 << 1) | 1 == 33.
    let _ = writeln!(serial, "QTEST: boot ok");
    // SAFETY: port 0xf4 is the isa-debug-exit device when attached; writing
    // 0x10 asks QEMU to exit with code 33. Without the device the write is a
    // no-op.
    unsafe {
        core::arch::asm!(
            "out dx, al",
            in("dx") 0xf4u16,
            in("al") 0x10u8,
            options(nomem, nostack, preserves_flags),
        );
    }

    loop {
        hlt();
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

/// Halt the CPU until the next interrupt.
#[inline]
fn hlt() {
    // SAFETY: `hlt` only idles the CPU until an interrupt arrives; it is
    // always safe to execute.
    unsafe {
        core::arch::asm!("hlt", options(nomem, nostack, preserves_flags));
    }
}

/// Kernel panic handler: halt forever.
#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    loop {
        hlt();
    }
}
