//! Human-readable hardware report and its boot self-test.
//!
//! The report is generated in the kernel, where the CPUID leaves, frame
//! statistics, ACPI snapshot, PCI binding table, block devices, USB device
//! counts, and input counters live, and copied to userland through one `Info`
//! query. `hwinfo` is a thin reader.
//!
//! The boot self-test renders the same report into memory and checks that every
//! section is present. It runs before userland starts, so a missing section is
//! visible in the boot log instead of in a tool that cannot be launched.

use core::fmt::{self, Write};

use centaur_cpu::CpuIdentity;
use centaur_mm::PAGE_SIZE;

use crate::{acpi, apic, block, cpu, input, mm, pci, timer, xhci};

/// Render the hardware report.
pub fn write_report(out: &mut impl Write) -> fmt::Result {
    writeln!(out, "CentaurOS hardware report")?;
    writeln!(out, "version: {}", centaur_abi::VERSION_STRING)?;
    writeln!(
        out,
        "boot: console={} mitigations={} fb_log={}",
        match (
            crate::bootopts::serial_enabled(),
            crate::bootopts::fb_enabled()
        ) {
            (true, true) => "both",
            (true, false) => "serial",
            (false, true) => "fb",
            (false, false) => "none",
        },
        crate::bootopts::mitigations(),
        crate::bootopts::fb_log(),
    )?;

    let identity = CpuIdentity::decode(cpu::cpuid(0, 0), cpu::cpuid(1, 0));
    writeln!(
        out,
        "cpu: {} family {} model {} stepping {}",
        identity.vendor, identity.family, identity.model, identity.stepping
    )?;
    write!(out, "cpu: features ")?;
    crate::features::features().summary(out)?;
    writeln!(out)?;
    writeln!(
        out,
        "cpu: tsc_hz={} apic={}",
        timer::tsc_hz(),
        apic::mode_name()
    )?;

    let stats = mm::frame::stats();
    writeln!(
        out,
        "memory: usable={} MiB free={} MiB allocated={} MiB",
        frames_to_mib(stats.usable_frames),
        frames_to_mib(stats.free_frames),
        frames_to_mib(stats.allocated_frames),
    )?;

    match acpi::info() {
        Some(info) => {
            let s5 = match info.s5 {
                Some(types) => alloc::format!("{}/{}", types.sleep_a, types.sleep_b),
                None => alloc::string::String::from("fallback"),
            };
            writeln!(
                out,
                "acpi: madt={} lapic={:#x} ioapics={} hpet={} mcfg={} s5={}",
                info.madt_found,
                info.lapic_address,
                info.ioapics.len(),
                info.hpet.is_some(),
                info.mcfg_entries,
                s5,
            )?;
        }
        None => writeln!(out, "acpi: unavailable")?,
    }

    let mut devices = 0;
    for info in pci::device_infos() {
        devices += 1;
        writeln!(
            out,
            "pci: {} {:04x}:{:04x} class={:06x} driver={}",
            info.address,
            info.vendor_id,
            info.device_id,
            info.class_code(),
            pci::driver_for(info.address).unwrap_or("-"),
        )?;
    }
    if devices == 0 {
        writeln!(out, "pci: no devices")?;
    }

    let mut storage = 0;
    for entry in block::named_devices().into_iter().flatten() {
        let (name, device) = entry;
        storage += 1;
        writeln!(
            out,
            "storage: {} blocks={} block_size={} capacity_mib={}",
            name,
            device.block_count(),
            device.block_size(),
            (device.capacity_bytes() / (1024 * 1024)),
        )?;
    }
    if storage == 0 {
        writeln!(out, "storage: none")?;
    }

    writeln!(
        out,
        "usb: ready={} devices={} keyboards={} mice={} keys={} mouse={}",
        xhci::ready(),
        xhci::device_count(),
        xhci::keyboards(),
        xhci::mice(),
        xhci::keyboard_events(),
        xhci::mouse_events(),
    )?;
    writeln!(out, "input: ps2_irqs={}", input::irq_count(),)?;
    Ok(())
}

fn frames_to_mib(frames: u64) -> u64 {
    frames.saturating_mul(PAGE_SIZE) / (1024 * 1024)
}

/// Render the report and verify that every section is present.
///
/// Returns the report length on success and zero on failure. Prints a qtest
/// marker so the boot gate can assert it.
#[cfg(feature = "selftest")]
pub fn self_test() -> usize {
    let mut text = alloc::string::String::new();
    if write_report(&mut text).is_err() {
        crate::kqtest!("QTEST: hwinfo render failed");
        return 0;
    }
    let sections = [
        "cpu:", "memory:", "acpi:", "pci:", "storage:", "usb:", "input:",
    ];
    if !sections.iter().all(|section| text.contains(section)) {
        crate::kqtest!("QTEST: hwinfo incomplete");
        return 0;
    }
    crate::kqtest!("QTEST: hwinfo ok bytes={}", text.len());
    text.len()
}
