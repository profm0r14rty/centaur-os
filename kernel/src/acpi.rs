//! ACPI table discovery and platform description.
//!
//! The kernel does not interpret AML. It walks the RSDP/XSDT/RSDT, validates
//! checksums through [`centaur_acpi`], and extracts the static hardware
//! description Phase 2 needs: MADT (LAPIC, IOAPIC, interrupt overrides, NMI),
//! HPET, MCFG, and FADT. Everything is copied into [`AcpiInfo`] before the
//! table pages are forgotten; no firmware structure is used at run time.

use centaur_acpi::madt::MadtEntry;
use centaur_acpi::{
    find_s5, Fadt, Hpet, IoApic, IoApicSet, Madt, Mcfg, McfgEntry, Rsdp, SdtEntries, SdtHeader,
    SleepTypes,
};
use centaur_lock::IrqSpinLock;
use centaur_log::{info, warn};

/// Maximum number of interrupt-source overrides retained.
pub const MAX_ISO: usize = 16;

/// The parsed platform description, kept for diagnostics.
static SNAPSHOT: IrqSpinLock<Option<AcpiInfo>> = IrqSpinLock::new(None);

/// Return the platform description captured at boot.
pub fn info() -> Option<AcpiInfo> {
    *SNAPSHOT.lock()
}
/// Maximum number of MCFG regions retained (one per PCI segment).
pub const MAX_MCFG: usize = 8;

/// An Interrupt Source Override.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Iso {
    /// Bus-relative source IRQ (normally an ISA IRQ).
    pub source: u8,
    /// Global system interrupt the source is wired to.
    pub gsi: u32,
    /// MPS INTI flags: bit 0 polarity, bit 1 trigger mode.
    pub flags: u16,
}

/// The platform description extracted from ACPI static tables.
#[derive(Clone, Copy, Debug)]
pub struct AcpiInfo {
    /// Physical address of the local APIC registers.
    pub lapic_address: u64,
    /// Boot processor APIC id (x2APIC ids fit in 32 bits).
    pub lapic_id: u32,
    /// Number of enabled local APICs in the MADT.
    ///
    /// Used to keep the bootstrap processor in xAPIC mode until every
    /// application processor is online: Limine releases parked APs through the
    /// memory-mapped local APIC, which x2APIC mode disables.
    pub lapic_count: usize,
    /// I/O APICs from the MADT, sorted by GSI base.
    pub ioapics: IoApicSet,
    /// Interrupt source overrides.
    pub isos: [Option<Iso>; MAX_ISO],
    /// Number of valid entries in [`AcpiInfo::isos`].
    pub iso_count: usize,
    /// HPET description table, if present.
    pub hpet: Option<Hpet>,
    /// FADT, if present.
    pub fadt: Option<Fadt>,
    /// Number of MCFG allocation entries.
    pub mcfg_entries: usize,
    /// MCFG allocation entries (ECAM windows), one per PCI segment.
    pub mcfg: [Option<McfgEntry>; MAX_MCFG],
    /// Physical base address of the first MCFG region.
    pub mcfg_first: Option<u64>,
    /// Whether a MADT was found.
    pub madt_found: bool,
    /// `_S5` sleep types scanned from the DSDT, when present.
    pub s5: Option<SleepTypes>,
}

impl AcpiInfo {
    /// Find the override for an ISA IRQ, if the firmware provided one.
    pub fn iso_for(&self, irq: u8) -> Option<Iso> {
        self.isos
            .iter()
            .flatten()
            .copied()
            .find(|iso| iso.source == irq)
    }
}

/// Walk the ACPI tables starting from Limine's RSDP address.
///
/// `rsdp_address` may be virtual (Limine base revisions other than 3) or
/// physical; the higher-half direct map offset is used to normalise it. Returns
/// `None` when the RSDP is absent or unreadable.
pub fn init(rsdp_address: u64, hhdm: u64) -> Option<AcpiInfo> {
    if rsdp_address == 0 {
        warn!(target: "acpi", "no RSDP from the bootloader");
        return None;
    }
    let rsdp_virtual = if rsdp_address >= hhdm {
        rsdp_address
    } else {
        hhdm.checked_add(rsdp_address)?
    };

    // Read the ACPI 1.0 prefix first to learn the revision, then re-read the
    // full 36-byte structure for ACPI 2.0+.
    let prefix = bytes_at(rsdp_virtual, 20)?;
    let revision = *prefix.get(15)?;
    let length = if revision >= 2 { 36 } else { 20 };
    let rsdp_bytes = bytes_at(rsdp_virtual, length)?;
    let rsdp = match Rsdp::parse(rsdp_bytes) {
        Ok(rsdp) => rsdp,
        Err(error) => {
            warn!(target: "acpi", "invalid RSDP: {}", error);
            return None;
        }
    };
    info!(
        target: "acpi",
        "RSDP revision {} at {:#x} ({} root)",
        rsdp.revision,
        rsdp_virtual,
        if rsdp.uses_xsdt() { "XSDT" } else { "RSDT" }
    );

    let root_address = rsdp.root_table_address();
    let root_header_bytes = bytes_at(hhdm.checked_add(root_address)?, 36)?;
    let root_header = match SdtHeader::parse(root_header_bytes) {
        Ok(header) => header,
        Err(error) => {
            warn!(target: "acpi", "invalid root table header: {}", error);
            return None;
        }
    };
    let root = bytes_at(hhdm.checked_add(root_address)?, root_header.length as usize)?;
    let entries = match SdtEntries::parse(root, rsdp.uses_xsdt()) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(target: "acpi", "invalid root table: {}", error);
            return None;
        }
    };

    let mut info = AcpiInfo {
        lapic_address: 0,
        lapic_id: u32::MAX,
        lapic_count: 0,
        ioapics: IoApicSet::empty(),
        isos: [None; MAX_ISO],
        iso_count: 0,
        hpet: None,
        fadt: None,
        mcfg_entries: 0,
        mcfg: [None; MAX_MCFG],
        mcfg_first: None,
        madt_found: false,
        s5: None,
    };

    for address in entries {
        let Some(virt) = hhdm.checked_add(address) else {
            warn!(target: "acpi", "table address overflow: {:#x}", address);
            continue;
        };
        let Some(header_bytes) = bytes_at(virt, 36) else {
            warn!(target: "acpi", "unreadable table header at {:#x}", address);
            continue;
        };
        let header = match SdtHeader::parse(header_bytes) {
            Ok(header) => header,
            Err(error) => {
                warn!(target: "acpi", "bad header at {:#x}: {}", address, error);
                continue;
            }
        };
        let Some(table) = bytes_at(virt, header.length as usize) else {
            warn!(
                target: "acpi",
                "unreadable table {} at {:#x} (len {})",
                signature(&header),
                address,
                header.length
            );
            continue;
        };
        if let Err(error) = SdtHeader::validate(table) {
            warn!(
                target: "acpi",
                "rejecting table {}: {}",
                signature(&header),
                error
            );
            continue;
        }
        info!(
            target: "acpi",
            "table {} at {:#x} len {} rev {}",
            signature(&header),
            address,
            header.length,
            header.revision
        );
        parse_table(table, &mut info);
    }

    scan_dsdt(&mut info, hhdm);

    if !info.madt_found {
        warn!(target: "acpi", "no MADT found; APIC bring-up is unavailable");
    }
    *SNAPSHOT.lock() = Some(info);
    Some(info)
}

/// Parse one validated table into `info`.
fn parse_table(table: &[u8], info: &mut AcpiInfo) {
    if table.starts_with(b"APIC") {
        match Madt::parse(table) {
            Ok(madt) => {
                info.madt_found = true;
                info.lapic_address = u64::from(madt.local_apic_address);
                info!(
                    target: "acpi",
                    "MADT: local APIC at {:#x} flags {:#x}",
                    madt.local_apic_address,
                    madt.flags
                );
                for entry in madt.entries() {
                    parse_madt_entry(entry, info);
                }
            }
            Err(error) => warn!(target: "acpi", "invalid MADT: {}", error),
        }
    } else if table.starts_with(b"HPET") {
        match Hpet::parse(table) {
            Ok(hpet) => {
                info!(
                    target: "acpi",
                    "HPET: base {:#x} (space {})",
                    hpet.base_address.address,
                    hpet.base_address.address_space
                );
                info.hpet = Some(hpet);
            }
            Err(error) => warn!(target: "acpi", "invalid HPET: {}", error),
        }
    } else if table.starts_with(b"MCFG") {
        match Mcfg::parse(table) {
            Ok(mcfg) => {
                info.mcfg_entries = mcfg.len();
                let mut stored = 0;
                for entry in mcfg.entries() {
                    info!(
                        target: "acpi",
                        "MCFG: segment {} ECAM {:#x} bus {:#x}-{:#x}",
                        entry.pci_segment,
                        entry.base_address,
                        entry.start_bus,
                        entry.end_bus
                    );
                    if stored == 0 {
                        info.mcfg_first = Some(entry.base_address);
                    }
                    if stored < MAX_MCFG {
                        info.mcfg[stored] = Some(entry);
                        stored += 1;
                    }
                }
                if mcfg.len() > MAX_MCFG {
                    warn!(target: "acpi", "too many MCFG regions; keeping the first {}", MAX_MCFG);
                }
            }
            Err(error) => warn!(target: "acpi", "invalid MCFG: {}", error),
        }
    } else if table.starts_with(b"FACP") {
        match Fadt::parse(table) {
            Ok(fadt) => {
                info!(
                    target: "acpi",
                    "FADT: PM timer port {:#x} 32-bit={} flags {:#x}",
                    fadt.pm_timer_block,
                    fadt.pm_timer_32_bit,
                    fadt.flags
                );
                info.fadt = Some(fadt);
            }
            Err(error) => warn!(target: "acpi", "invalid FADT: {}", error),
        }
    }
}

/// Read the DSDT and scan it for the `_S5` package.
///
/// The table is only scanned, never interpreted. Failure is logged and leaves
/// [`AcpiInfo::s5`] empty; the power driver then keeps its conventional
/// fallback values.
fn scan_dsdt(info: &mut AcpiInfo, hhdm: u64) {
    let Some(fadt) = info.fadt else {
        return;
    };
    if fadt.dsdt_address == 0 {
        warn!(target: "acpi", "FADT has no DSDT address; _S5 scan skipped");
        return;
    }
    let Some(virtual_address) = hhdm.checked_add(fadt.dsdt_address) else {
        warn!(target: "acpi", "DSDT address overflows: {:#x}", fadt.dsdt_address);
        return;
    };
    let Some(header_bytes) = bytes_at(virtual_address, 36) else {
        warn!(target: "acpi", "unreadable DSDT header at {:#x}", fadt.dsdt_address);
        return;
    };
    let Ok(header) = SdtHeader::parse(header_bytes) else {
        warn!(target: "acpi", "bad DSDT header at {:#x}", fadt.dsdt_address);
        return;
    };
    let Some(table) = bytes_at(virtual_address, header.length as usize) else {
        warn!(
            target: "acpi",
            "unreadable DSDT at {:#x} (len {})",
            fadt.dsdt_address,
            header.length
        );
        return;
    };
    if let Err(error) = SdtHeader::validate(table) {
        warn!(target: "acpi", "rejecting DSDT at {:#x}: {}", fadt.dsdt_address, error);
        return;
    }
    match find_s5(table) {
        Some(types) => {
            info!(
                target: "acpi",
                "DSDT _S5 = ({}, {})",
                types.sleep_a,
                types.sleep_b
            );
            info.s5 = Some(types);
        }
        None => warn!(
            target: "acpi",
            "DSDT at {:#x} has no readable _S5 package; using fallback sleep types",
            fadt.dsdt_address
        ),
    }
}

/// Copy one MADT entry into `info`.
fn parse_madt_entry(entry: MadtEntry<'_>, info: &mut AcpiInfo) {
    match entry {
        MadtEntry::LocalApic {
            processor_id,
            apic_id,
            flags,
        } => {
            let enabled = flags & 1 != 0;
            info!(
                target: "acpi",
                "MADT: LAPIC processor {} id {} {}",
                processor_id,
                apic_id,
                if enabled { "enabled" } else { "disabled" }
            );
            if enabled && (info.lapic_id == u32::MAX || processor_id == 0) {
                info.lapic_id = u32::from(apic_id);
            }
            if enabled {
                info.lapic_count += 1;
            }
        }
        MadtEntry::X2Apic {
            processor_id,
            apic_id,
            flags,
        } => {
            let enabled = flags & 1 != 0;
            info!(
                target: "acpi",
                "MADT: x2APIC processor {} id {} {}",
                processor_id,
                apic_id,
                if enabled { "enabled" } else { "disabled" }
            );
            if enabled && (info.lapic_id == u32::MAX || processor_id == 0) {
                info.lapic_id = apic_id;
            }
            if enabled {
                info.lapic_count += 1;
            }
        }
        MadtEntry::IoApic {
            id,
            address,
            gsi_base,
        } => {
            info!(
                target: "acpi",
                "MADT: IOAPIC id {} at {:#x} gsi base {}",
                id,
                address,
                gsi_base
            );
            if !info.ioapics.push(IoApic {
                id,
                address: u64::from(address),
                gsi_base,
            }) {
                warn!(
                    target: "acpi",
                    "ignoring duplicate or excess I/O APIC id {} at {:#x}",
                    id,
                    address
                );
            }
        }
        MadtEntry::InterruptSourceOverride {
            source, gsi, flags, ..
        } => {
            info!(
                target: "acpi",
                "MADT: ISO ISA IRQ {} -> GSI {} flags {:#x}",
                source,
                gsi,
                flags
            );
            if info.iso_count < MAX_ISO {
                info.isos[info.iso_count] = Some(Iso { source, gsi, flags });
                info.iso_count += 1;
            } else {
                warn!(target: "acpi", "too many interrupt-source overrides");
            }
        }
        MadtEntry::NmiSource { flags, gsi } => {
            info!(
                target: "acpi",
                "MADT: NMI source GSI {} flags {:#x}",
                gsi,
                flags
            );
        }
        MadtEntry::LocalApicNmi {
            processor_id,
            flags,
            lint,
        } => {
            info!(
                target: "acpi",
                "MADT: LAPIC NMI processor {} LINT{} flags {:#x}",
                processor_id,
                lint,
                flags
            );
        }
        MadtEntry::X2ApicNmi {
            processor_id,
            flags,
            lint,
        } => {
            info!(
                target: "acpi",
                "MADT: x2APIC NMI processor {} LINT{} flags {:#x}",
                processor_id,
                lint,
                flags
            );
        }
        MadtEntry::LocalApicAddressOverride { address } => {
            info!(
                target: "acpi",
                "MADT: local APIC address override {:#x}",
                address
            );
            info.lapic_address = address;
        }
        MadtEntry::Unknown { type_, .. } => {
            warn!(target: "acpi", "MADT: unknown entry type {}", type_);
        }
    }
}

/// A printable four-character signature.
fn signature(header: &SdtHeader) -> &str {
    core::str::from_utf8(&header.signature).unwrap_or("????")
}

/// Return a byte slice over a virtual address that Limine's HHDM maps.
///
/// The caller must pass an address inside the direct map for `length` bytes.
/// ACPI tables come from the firmware memory map, which Limine maps; the length
/// is validated against the table's own header before this is called for the
/// full table.
fn bytes_at(virtual_address: u64, length: usize) -> Option<&'static [u8]> {
    if length == 0 {
        return None;
    }
    let _end = virtual_address.checked_add(length as u64)?;
    let start = usize::try_from(virtual_address).ok()?;
    // SAFETY: the callers pass addresses derived from Limine's HHDM offset and
    // ACPI table headers. The length is bounded by the table's own validated
    // length, so the range lies inside mapped physical memory.
    Some(unsafe { core::slice::from_raw_parts(start as *const u8, length) })
}
