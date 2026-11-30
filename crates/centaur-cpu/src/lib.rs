#![deny(missing_docs)]
//! Pure x86-64 CPU support logic for the Chiron kernel.
//!
//! This crate contains everything about CPU bring-up that can be expressed as
//! data transformation: GDT/TSS/IDT descriptor encoding, the layout of the trap
//! frame shared with the assembly entry stubs, vector classification, page-fault
//! error decoding, and CPUID feature extraction. None of it executes privileged
//! instructions, so the whole crate is unit-tested on the host.
//!
//! The kernel keeps only the tiny amount of glue that loads the tables and
//! touches MSRs/control registers.

#![no_std]

pub mod cpuid;
pub mod descriptor;
pub mod fpu;
pub mod trap;

pub use cpuid::{
    tsc_hz_from_leaf15, tsc_hz_from_leaf16, CpuFeatures, CpuIdentity, CpuidResult, TscFrequency,
    TscSource,
};
pub use descriptor::{
    tss_descriptor, user_code_descriptor, user_data_descriptor, DescriptorTablePointer, IdtEntry,
    KERNEL_CODE_SELECTOR, KERNEL_DATA_SELECTOR, TSS_SELECTOR, USER_CODE_SELECTOR,
    USER_DATA_SELECTOR,
};
pub use fpu::{
    round_up_64, FpuMode, FpuSupport, FXSAVE_AREA_BYTES, MAX_AREA_BYTES, XCR0_AVX, XCR0_SSE,
    XCR0_X87, XSAVE_AVX_BYTES, XSAVE_LEGACY_BYTES,
};
pub use trap::{
    page_fault_description, vector_has_error_code, vector_name, PageFaultError, TrapFrame,
};
