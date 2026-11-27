//! Trap-frame layout and exception metadata.
//!
//! The assembly stubs in `kernel/src/arch/isr_stubs.s` push registers in the
//! exact order declared by [`TrapFrame`]. Each stub first pushes a dummy error
//! code when the CPU does not supply one, then the vector number, then all
//! fifteen general-purpose registers. The resulting stack layout is the same
//! for every vector, which lets one Rust dispatcher handle all 256 gates.

use core::fmt;

/// Saved machine state on interrupt entry.
///
/// Field order is architectural: it matches the ascending stack addresses after
/// the common assembly entry has pushed the general-purpose registers. The
/// trailing `rsp` and `ss` fields are only valid when [`TrapFrame::is_user`]
/// returns `true`; the CPU does not push them for ring-0 interrupts.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrapFrame {
    /// Saved `R15`.
    pub r15: u64,
    /// Saved `R14`.
    pub r14: u64,
    /// Saved `R13`.
    pub r13: u64,
    /// Saved `R12`.
    pub r12: u64,
    /// Saved `R11`.
    pub r11: u64,
    /// Saved `R10`.
    pub r10: u64,
    /// Saved `R9`.
    pub r9: u64,
    /// Saved `R8`.
    pub r8: u64,
    /// Saved `RDI`.
    pub rdi: u64,
    /// Saved `RSI`.
    pub rsi: u64,
    /// Saved `RBP`.
    pub rbp: u64,
    /// Saved `RDX`.
    pub rdx: u64,
    /// Saved `RCX`.
    pub rcx: u64,
    /// Saved `RBX`.
    pub rbx: u64,
    /// Saved `RAX`.
    pub rax: u64,
    /// Vector number pushed by the stub.
    pub vector: u64,
    /// Error code, or zero when the CPU does not push one.
    pub error: u64,
    /// Instruction pointer at the time of the interrupt.
    pub rip: u64,
    /// Code selector at the time of the interrupt.
    pub cs: u64,
    /// Saved `RFLAGS`.
    pub rflags: u64,
    /// Saved stack pointer (valid for ring-3 interrupts only).
    pub rsp: u64,
    /// Saved stack selector (valid for ring-3 interrupts only).
    pub ss: u64,
}

impl TrapFrame {
    /// Return `true` when the interrupt came from ring 3.
    pub const fn is_user(&self) -> bool {
        self.cs & 3 == 3
    }

    /// Return the privilege level of the interrupted context.
    pub const fn cpl(&self) -> u64 {
        self.cs & 3
    }

    /// Write a complete register dump.
    ///
    /// Called from fatal exception handlers and from the double-fault path, so
    /// it must not allocate and must remain readable on a serial console.
    pub fn write_debug(&self, out: &mut impl fmt::Write) -> fmt::Result {
        writeln!(
            out,
            "  vector={} ({}) error={:#x}",
            self.vector,
            vector_name(self.vector as u8),
            self.error
        )?;
        writeln!(
            out,
            "  rip={:#018x} cs={:#06x} rflags={:#018x}",
            self.rip, self.cs, self.rflags
        )?;
        if self.is_user() {
            writeln!(out, "  rsp={:#018x} ss={:#06x}", self.rsp, self.ss)?;
        } else {
            writeln!(out, "  rsp=<ring0 frame> ss=<ring0 frame>")?;
        }
        writeln!(
            out,
            "  rax={:#018x} rbx={:#018x} rcx={:#018x} rdx={:#018x}",
            self.rax, self.rbx, self.rcx, self.rdx
        )?;
        if self.is_user() {
            writeln!(
                out,
                "  rsi={:#018x} rdi={:#018x} rbp={:#018x} rsp={:#018x}",
                self.rsi, self.rdi, self.rbp, self.rsp
            )?;
        } else {
            writeln!(
                out,
                "  rsi={:#018x} rdi={:#018x} rbp={:#018x}",
                self.rsi, self.rdi, self.rbp
            )?;
        }
        writeln!(
            out,
            "  r8 ={:#018x} r9 ={:#018x} r10={:#018x} r11={:#018x}",
            self.r8, self.r9, self.r10, self.r11
        )?;
        writeln!(
            out,
            "  r12={:#018x} r13={:#018x} r14={:#018x} r15={:#018x}",
            self.r12, self.r13, self.r14, self.r15
        )
    }
}

/// Return `true` when the CPU pushes an error code for `vector`.
///
/// All other vectors need a dummy zero pushed by the stub so the common frame
/// layout stays uniform.
pub const fn vector_has_error_code(vector: u8) -> bool {
    matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30)
}

/// A short mnemonic for an exception or interrupt vector.
pub const fn vector_name(vector: u8) -> &'static str {
    match vector {
        0 => "#DE divide error",
        1 => "#DB debug",
        2 => "NMI",
        3 => "#BP breakpoint",
        4 => "#OF overflow",
        5 => "#BR bound range",
        6 => "#UD invalid opcode",
        7 => "#NM device not available",
        8 => "#DF double fault",
        10 => "#TS invalid TSS",
        11 => "#NP segment not present",
        12 => "#SS stack-segment fault",
        13 => "#GP general protection",
        14 => "#PF page fault",
        16 => "#MF x87 floating-point",
        17 => "#AC alignment check",
        18 => "#MC machine check",
        19 => "#XM SIMD floating-point",
        20 => "#VE virtualisation",
        21 => "#CP control protection",
        29 => "#VC VMM communication",
        30 => "#SX security",
        64 => "timer tick",
        0xFE => "APIC error",
        0xFF => "APIC spurious",
        _ => "unknown",
    }
}

/// Decoded `#PF` error-code bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageFaultError {
    /// The raw error code.
    pub raw: u64,
    /// The fault was caused by a protection violation rather than a
    /// non-present page.
    pub protection: bool,
    /// The access was a write.
    pub write: bool,
    /// The access came from user mode.
    pub user: bool,
    /// A reserved bit was set in a paging-structure entry.
    pub reserved: bool,
    /// The access was an instruction fetch.
    pub instruction: bool,
    /// The access was for protection-key purposes.
    pub protection_key: bool,
    /// The fault was a shadow-stack access.
    pub shadow_stack: bool,
    /// The fault was an SGX access.
    pub sgx: bool,
}

impl PageFaultError {
    /// Decode an error code.
    pub const fn decode(raw: u64) -> Self {
        Self {
            raw,
            protection: raw & (1 << 0) != 0,
            write: raw & (1 << 1) != 0,
            user: raw & (1 << 2) != 0,
            reserved: raw & (1 << 3) != 0,
            instruction: raw & (1 << 4) != 0,
            protection_key: raw & (1 << 5) != 0,
            shadow_stack: raw & (1 << 6) != 0,
            sgx: raw & (1 << 15) != 0,
        }
    }
}

impl fmt::Display for PageFaultError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {}{}{}{}{}{}",
            if self.protection {
                "protection-violation"
            } else {
                "not-present"
            },
            if self.write { "write" } else { "read" },
            if self.user { "user " } else { "kernel " },
            if self.reserved { "reserved-bit " } else { "" },
            if self.instruction {
                "instruction-fetch "
            } else {
                ""
            },
            if self.protection_key {
                "protection-key "
            } else {
                ""
            },
            if self.shadow_stack {
                "shadow-stack "
            } else {
                ""
            },
            if self.sgx { "sgx " } else { "" }
        )
    }
}

/// Format a page-fault error code and the faulting address.
pub fn page_fault_description(error: u64, address: u64) -> impl fmt::Display {
    let decoded = PageFaultError::decode(error);
    PageFaultDescription { decoded, address }
}

struct PageFaultDescription {
    decoded: PageFaultError,
    address: u64,
}

impl fmt::Display for PageFaultDescription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at {:#018x} (raw {:#x})",
            self.decoded, self.address, self.decoded.raw
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::mem::{offset_of, size_of};

    #[test]
    fn trap_frame_layout_matches_the_assembly_offsets() {
        assert_eq!(size_of::<TrapFrame>(), 176);
        assert_eq!(offset_of!(TrapFrame, r15), 0);
        assert_eq!(offset_of!(TrapFrame, rax), 112);
        assert_eq!(offset_of!(TrapFrame, vector), 120);
        assert_eq!(offset_of!(TrapFrame, error), 128);
        assert_eq!(offset_of!(TrapFrame, rip), 136);
        assert_eq!(offset_of!(TrapFrame, cs), 144);
        assert_eq!(offset_of!(TrapFrame, rflags), 152);
        assert_eq!(offset_of!(TrapFrame, rsp), 160);
        assert_eq!(offset_of!(TrapFrame, ss), 168);
    }

    #[test]
    fn only_architectural_vectors_carry_error_codes() {
        for vector in 0..=255u8 {
            assert_eq!(
                vector_has_error_code(vector),
                matches!(vector, 8 | 10 | 11 | 12 | 13 | 14 | 17 | 21 | 29 | 30),
                "vector {vector}"
            );
        }
    }

    #[test]
    fn user_frames_are_detected_from_cs_rpl() {
        let mut frame = TrapFrame {
            cs: 0x08,
            ..TrapFrame::default()
        };
        assert!(!frame.is_user());
        assert_eq!(frame.cpl(), 0);
        frame.cs = 0x20 | 3;
        assert!(frame.is_user());
        assert_eq!(frame.cpl(), 3);
    }

    #[test]
    fn page_fault_error_bits_decode_independently() {
        assert_eq!(PageFaultError::decode(0), PageFaultError::default());
        let error = PageFaultError::decode(0b1_0000_0001_0111);
        assert!(error.protection);
        assert!(error.write);
        assert!(error.user);
        assert!(error.instruction);
        assert!(!error.reserved);
        let error = PageFaultError::decode(0x8000);
        assert!(error.sgx);
    }

    #[test]
    fn page_fault_description_mentions_address_and_kind() {
        use core::fmt::Write as _;

        struct Buffer {
            bytes: [u8; 160],
            len: usize,
        }
        impl fmt::Write for Buffer {
            fn write_str(&mut self, s: &str) -> fmt::Result {
                let end = self.len + s.len();
                if end > self.bytes.len() {
                    return Err(fmt::Error);
                }
                self.bytes[self.len..end].copy_from_slice(s.as_bytes());
                self.len = end;
                Ok(())
            }
        }
        let mut buffer = Buffer {
            bytes: [0; 160],
            len: 0,
        };
        write!(
            &mut buffer,
            "{}",
            page_fault_description(0b111, 0xDEAD_BEEF)
        )
        .expect("buffer is large enough");
        let text = core::str::from_utf8(&buffer.bytes[..buffer.len]).expect("valid UTF-8");
        assert!(text.contains("protection-violation"));
        assert!(text.contains("write"));
        assert!(text.contains("user"));
        assert!(text.contains("0x00000000deadbeef"));
    }

    #[test]
    fn vector_names_cover_the_documented_exceptions() {
        assert_eq!(vector_name(0), "#DE divide error");
        assert_eq!(vector_name(8), "#DF double fault");
        assert_eq!(vector_name(13), "#GP general protection");
        assert_eq!(vector_name(14), "#PF page fault");
        assert_eq!(vector_name(18), "#MC machine check");
        assert_eq!(vector_name(200), "unknown");
    }
}
